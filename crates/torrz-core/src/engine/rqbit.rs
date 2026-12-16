//! The real engine: a `librqbit` session on its own tokio runtime. Every method blocks the calling
//! thread, so none of them may be called from the UI thread.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Context;
use librqbit::api::{TorrentDetailsResponseFile, TorrentIdOrHash};
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ListenerMode, ListenerOptions, Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState};

use super::{Engine, announces::Announces};
use crate::model::{Detail, FileEntry, Peer, SessionStats, Snapshot, Torrent, TorrentState, bucket_pieces};

pub struct RqbitEngine {
    rt: tokio::runtime::Runtime,
    announces: Announces,
    dispatch: tracing::Dispatch,
    api: Api,
    download_dir: PathBuf,
    /// Where librqbit keeps each torrent's `.torrent` and resume bitfield.
    session_dir: PathBuf,
    /// The inspected torrent's peers as last seen, to turn their byte counts into speeds.
    peer_samples: Mutex<HashMap<(u64, String), PeerSample>>,
    /// How long an add may spend finding a torrent on the network ([`LOOKUP_LIMIT`]).
    lookup_limit: std::time::Duration,
}

/// A peer's byte counts when last measured, and the speeds worked out then.
struct PeerSample {
    at: Instant,
    fetched: u64,
    uploaded: u64,
    down: u64,
    up: u64,
}

/// librqbit counts bytes per peer but not speed: the speed is the change since the last
/// sample. A sample under half a second old keeps the speed it had, so a second snapshot taken
/// close behind another (a `torrz show`) doesn't read as a stall.
fn measure_peers(samples: &Mutex<HashMap<(u64, String), PeerSample>>, id: u64, peers: &mut [Peer]) {
    let mut g = samples.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    g.retain(|(t, addr), _| *t == id && peers.iter().any(|p| &p.addr == addr));
    for p in peers {
        let s = g.entry((id, p.addr.clone())).or_insert(PeerSample { at: now, fetched: p.downloaded, uploaded: p.uploaded, down: 0, up: 0 });
        let dt = now.duration_since(s.at).as_secs_f64();
        if dt >= 0.5 {
            s.down = (p.downloaded.saturating_sub(s.fetched) as f64 / dt) as u64;
            s.up = (p.uploaded.saturating_sub(s.uploaded) as f64 / dt) as u64;
            (s.at, s.fetched, s.uploaded) = (now, p.downloaded, p.uploaded);
        }
        (p.down, p.up) = (s.down, s.up);
    }
}

pub struct RqbitOptions {
    pub download_dir: PathBuf,
    /// Where the session keeps its torrent list and resume data.
    pub state_dir: PathBuf,
    pub listen_port: u16,
    /// Off in isolated tests, which also disable peer listeners, UPnP and local discovery.
    pub dht: bool,
}

impl RqbitEngine {
    pub fn start(o: RqbitOptions) -> anyhow::Result<Self> {
        raise_open_file_limit();
        let announces = Announces::default();
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        let dispatch = announces.configure(&mut builder);
        let _guard = tracing::dispatcher::set_default(&dispatch);
        let rt = builder.enable_all().thread_name("torrz-engine").build()?;
        std::fs::create_dir_all(&o.download_dir).with_context(|| format!("cannot create {}", o.download_dir.display()))?;
        std::fs::create_dir_all(&o.state_dir)?;
        let session_dir = o.state_dir.join("session");
        let opts = SessionOptions {
            fastresume: true,
            persistence: Some(SessionPersistenceConfig::Json { folder: Some(session_dir.clone()) }),
            listen: o.dht.then_some(ListenerOptions {
                mode: ListenerMode::TcpAndUtp,
                listen_addr: (std::net::Ipv6Addr::UNSPECIFIED, o.listen_port).into(),
                enable_upnp_port_forwarding: true,
                ..Default::default()
            }),
            client_name_and_version: Some(format!("Torrz {}", env!("CARGO_PKG_VERSION"))),
            dht: if o.dht { SessionOptions::default().dht } else { None },
            disable_local_service_discovery: !o.dht,
            ..Default::default()
        };
        let session: Arc<Session> = rt.block_on(Session::new_with_opts(o.download_dir.clone(), opts)).context("cannot start the torrent session")?;
        Ok(Self { rt, announces, dispatch, api: Api::new(session, None), download_dir: o.download_dir, session_dir, peer_samples: Mutex::default(), lookup_limit: LOOKUP_LIMIT })
    }

    /// Runs `fut`, giving up after the lookup limit when `lookup` says it is finding a torrent
    /// on the network. Dropping librqbit's search leaves nothing behind: the torrent isn't in the
    /// session until its metadata is in.
    fn limited<T>(&self, lookup: bool, source: &str, fut: impl std::future::Future<Output = T>) -> anyhow::Result<T> {
        match lookup {
            true => self.rt.block_on(async { tokio::time::timeout(self.lookup_limit, fut).await }).map_err(|_| not_found(source, self.lookup_limit)),
            false => Ok(self.rt.block_on(fut)),
        }
    }

    fn id(id: u64) -> TorrentIdOrHash {
        TorrentIdOrHash::Id(id as usize)
    }
}

fn err(e: librqbit::ApiError) -> anyhow::Error {
    anyhow::anyhow!("{e:#}")
}

impl Engine for RqbitEngine {
    fn snapshot(&self, detail: Option<u64>) -> Snapshot {
        // Entering the runtime lets librqbit's internals that expect a tokio context work.
        let _g = self.rt.enter();
        let session = self.api.session();
        let list = self.api.api_torrent_list_ext(librqbit::api::ApiTorrentListOpts { with_stats: true });
        let mut torrents = Vec::with_capacity(list.torrents.len());
        for t in list.torrents {
            let Some(id) = t.id else { continue };
            let Some(stats) = t.stats else { continue };
            let finished = stats.finished;
            let (down, up, live_peers, seen) = match &stats.live {
                Some(l) => (l.download_speed.as_bytes(), l.upload_speed.as_bytes(), l.snapshot.peer_stats.live, l.snapshot.peer_stats.seen),
                None => (0, 0, 0, 0),
            };
            let state = match stats.state {
                TorrentStatsState::Error => TorrentState::Error,
                TorrentStatsState::Initializing { .. } => TorrentState::Checking,
                TorrentStatsState::Paused if finished => TorrentState::Completed,
                TorrentStatsState::Paused => TorrentState::Paused,
                TorrentStatsState::Live if finished => TorrentState::Seeding,
                TorrentStatsState::Live => TorrentState::Downloading,
            };
            let handle = session.get(Self::id(id as u64));
            let (size, done) = handle
                .as_ref()
                .and_then(|h| {
                    let only = h.only_files();
                    h.with_metadata(|m| {
                        let files: Vec<_> = m.file_infos.iter().map(|f| (f.len, f.attrs.padding)).collect();
                        real_bytes(&files, only.as_deref(), &stats.file_progress, (stats.total_bytes, stats.progress_bytes))
                    })
                    .ok()
                })
                .unwrap_or((stats.total_bytes, stats.progress_bytes));
            let left = size.saturating_sub(done);
            let trackers = handle
                .as_ref()
                .map(|h| {
                    let mut v: Vec<String> = h.shared().trackers.iter().filter_map(|u| u.host_str().map(str::to_owned)).collect();
                    v.sort();
                    v.dedup();
                    v
                })
                .unwrap_or_default();
            let private = handle.as_ref().and_then(|h| h.with_metadata(|m| m.info.info().private).ok()).unwrap_or(false);
            torrents.push(Torrent {
                id: id as u64,
                name: t.name.unwrap_or_else(|| format!("{}…", &t.info_hash[..12.min(t.info_hash.len())])),
                hash: t.info_hash,
                state,
                error: stats.error,
                size,
                done,
                uploaded: stats.uploaded_bytes,
                down: if state == TorrentState::Downloading { down } else { 0 },
                up,
                eta_secs: (state == TorrentState::Downloading && down > 0).then(|| left / down),
                peers_live: live_peers,
                peers_seen: seen,
                pieces: t.total_pieces,
                save_path: t.output_folder,
                category: None,
                trackers,
                private,
            });
        }
        torrents.sort_by_key(|t| t.id);

        let ss = self.api.api_session_stats();
        let dht_nodes = self.api.api_dht_stats().map(|d| (d.routing_table_size + d.routing_table_size_v6) as u32).unwrap_or(0);
        let stats = SessionStats {
            down: ss.download_speed.as_bytes(),
            up: ss.upload_speed.as_bytes(),
            dht_nodes,
            port: session.announce_port(),
            limit_down: None,
            limit_up: None,
            alt_limits: false,
            free_disk: None,
            download_dir: self.download_dir.display().to_string(),
            ..Default::default()
        };

        let detail = detail.and_then(|id| {
            let d = self.api.api_torrent_details(Self::id(id)).ok()?;
            let progress = self.api.api_stats_v1(Self::id(id)).map(|s| s.file_progress).unwrap_or_default();
            let files = visible_files(d.files.unwrap_or_default(), &progress);
            let mut peers: Vec<Peer> = self
                .api
                .api_peer_stats(Self::id(id), Default::default())
                .map(|p| {
                    p.peers
                        .into_iter()
                        .map(|(addr, s)| {
                            let pieces = s.counters.downloaded_and_checked_pieces;
                            Peer {
                                addr,
                                client: s.client_name.unwrap_or_default(),
                                state: s.state.to_owned(),
                                downloaded: s.counters.fetched_bytes,
                                uploaded: s.counters.uploaded_bytes,
                                kind: s.conn_kind.map(|k| k.to_string()).unwrap_or_default(),
                                down: 0,
                                up: 0,
                                pieces,
                                piece_ms: if pieces == 0 { 0 } else { s.counters.total_piece_download_ms / pieces as u64 },
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            measure_peers(&self.peer_samples, id, &mut peers);
            // The fastest now first, then the ones that gave the most.
            peers.sort_by(|a, b| b.down.cmp(&a.down).then(b.downloaded.cmp(&a.downloaded)).then_with(|| a.addr.cmp(&b.addr)));
            let (piece_map, pieces_have) = match self.api.api_dump_haves(Self::id(id)) {
                Ok((bf, total)) => {
                    let total = total as usize;
                    (bucket_pieces(|i| bf.get(i).map(|b| *b).unwrap_or(false), total), bf.iter().take(total).filter(|b| **b).count() as u32)
                }
                Err(_) => (Vec::new(), 0),
            };
            let torrent = torrents.iter().find(|t| t.id == id)?;
            let handle = session.get(Self::id(id))?;
            let trackers = self.announces.entries(torrent, handle.shared().trackers.iter());
            Some(Detail { id, files, peers, trackers, piece_map, pieces_have })
        });
        Snapshot { torrents, session: stats, detail }
    }

    fn add(&self, source: &str, paused: bool, dir: Option<&str>, trackers: &[String]) -> anyhow::Result<u64> {
        let source = source.trim();
        anyhow::ensure!(!source.is_empty(), "nothing to add: give a magnet link, a URL or a .torrent file");
        // Magnet resolution can start the tracker monitors on this calling thread.
        let _guard = tracing::dispatcher::set_default(&self.dispatch);
        let mut trackers_opt = None;
        let add = match AddTorrent::from_cli_argument(source)? {
            // librqbit reads a magnet's trackers from the link alone. A private torrent rarely
            // comes as a magnet; one whose tracker carries a passkey is left as it is.
            AddTorrent::Url(m) if m.starts_with("magnet:") && !trackers.is_empty() && !magnet_tracker_urls(&m).iter().any(|t| crate::trackers::looks_private(t)) => {
                AddTorrent::Url(crate::trackers::magnet_with_trackers(&m, trackers).into())
            }
            AddTorrent::TorrentFileBytes(bytes) => {
                let private = librqbit::torrent_from_bytes(&bytes).map(|t| t.info.data.private).unwrap_or(true);
                if !private && !trackers.is_empty() {
                    trackers_opt = Some(trackers.to_vec());
                }
                AddTorrent::TorrentFileBytes(bytes)
            }
            // An http(s) URL is downloaded by librqbit, so whether it is private isn't known
            // here: it keeps its own trackers.
            other => other,
        };
        // A magnet is only a hash until some peer sends its metadata, and librqbit keeps asking the
        // DHT for one forever. A dead torrent would hang here without a word, so the search has a
        // limit. A link's .torrent download gets the same one.
        let lookup = matches!(add, AddTorrent::Url(_));
        let opts = || AddTorrentOptions { paused, overwrite: true, trackers: trackers_opt.clone(), ..Default::default() };
        let added = |add, o| -> anyhow::Result<u64> {
            let r = self.limited(lookup, source, self.api.api_add_torrent(add, Some(o)))?.map_err(err)?;
            r.id.map(|i| i as u64).context("the torrent was listed but not added")
        };
        let Some(dir) = dir else { return added(add, opts()) };

        // librqbit puts a torrent of several files in a folder of its own only in the session's
        // folder; a chosen folder gets the files loose. To match, the torrent is listed first (a
        // magnet's metadata is fetched now, as adding it would anyway), then added from its bytes,
        // which carry the magnet's trackers, into <dir>/<name>.
        let listed = self.limited(lookup, source, self.api.session().add_torrent(add, Some(AddTorrentOptions { list_only: true, ..opts() })))??;
        let l = match listed {
            AddTorrentResponse::ListOnly(l) => l,
            AddTorrentResponse::AlreadyManaged(id, _) | AddTorrentResponse::Added(id, _) => return Ok(id as u64),
        };
        let folder = match l.info.iter_file_details().nth(1) {
            Some(_) => std::path::Path::new(dir).join(own_folder(l.info.name().as_deref(), &l.info_hash.as_string())),
            None => dir.into(),
        };
        // A magnet's extra trackers are in its bytes by now; a file's come again through `opts`.
        let o = AddTorrentOptions { output_folder: Some(folder.display().to_string()), initial_peers: Some(l.seen_peers), only_files: l.only_files, ..opts() };
        added(AddTorrent::TorrentFileBytes(l.torrent_bytes), o)
    }

    fn add_trackers(&self, id: u64, extra: &[String]) -> anyhow::Result<(u64, usize)> {
        let _g = self.rt.enter();
        let h = self.api.session().get(Self::id(id)).with_context(|| format!("no torrent {id}"))?;
        let private = h.with_metadata(|m| m.info.info().private).map_err(|_| anyhow::anyhow!("#{id} has no metadata yet; try again once it starts downloading"))?;
        anyhow::ensure!(!private, "#{id} is a private torrent: it may only use its own tracker");
        let mut have: Vec<String> = h.shared().trackers.iter().map(|u| u.to_string()).collect();
        let hosts: Vec<String> = have.iter().filter_map(|u| crate::trackers::host(u)).collect();
        let new: Vec<String> = extra.iter().filter(|u| crate::trackers::host(u).is_some_and(|x| !hosts.contains(&x))).cloned().collect();
        if new.is_empty() {
            return Ok((id, 0));
        }
        // librqbit fixes a torrent's trackers when it starts, so it is added again with more.
        // Its resume bitfield is kept across, so it comes back after a spot check of its pieces
        // instead of hashing every byte again.
        let bytes = h.with_metadata(|m| m.torrent_bytes.clone()).map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let opts = |trackers: Option<Vec<String>>| AddTorrentOptions {
            paused: h.is_paused(),
            only_files: h.only_files(),
            output_folder: Some(h.output_folder().display().to_string()),
            overwrite: true,
            trackers,
            ..Default::default()
        };
        let (with, without) = (opts(Some(have.iter().chain(&new).cloned().collect())), opts(Some(std::mem::take(&mut have))));
        let hash = format!("{:?}", h.info_hash());
        let bitv = self.session_dir.join(format!("{hash}.bitv"));
        let kept = bitv.with_extension("bitv.keep");
        let saved = std::fs::copy(&bitv, &kept).is_ok();
        drop(h);
        self.rt.block_on(self.api.api_torrent_action_forget(Self::id(id))).map_err(err)?;
        self.announces.clear(&hash);
        if saved {
            let _ = std::fs::rename(&kept, &bitv);
        }
        let add = |o| self.rt.block_on(self.api.api_add_torrent(AddTorrent::TorrentFileBytes(bytes.clone()), Some(o)));
        let r = match add(with) {
            Ok(r) => r,
            // Never leave it gone: put it back as it was.
            Err(e) => {
                let back = add(without).map_err(err).context("and it couldn't be added back; add its .torrent again")?;
                anyhow::bail!("couldn't add the trackers to #{id} ({e:#}); it is back as #{}", back.id.unwrap_or_default());
            }
        };
        Ok((r.id.map(|i| i as u64).context("the torrent was listed but not added")?, new.len()))
    }

    fn pause(&self, id: u64) -> anyhow::Result<()> {
        self.rt.block_on(self.api.api_torrent_action_pause(Self::id(id))).map_err(err)?;
        if let Some(t) = self.api.session().get(Self::id(id)) {
            self.announces.clear(&format!("{:?}", t.info_hash()));
        }
        Ok(())
    }

    fn resume(&self, id: u64) -> anyhow::Result<()> {
        self.rt.block_on(self.api.api_torrent_action_start(Self::id(id))).map(|_| ()).map_err(err)
    }

    fn remove(&self, id: u64, delete_files: bool) -> anyhow::Result<()> {
        let hash = self.api.session().get(Self::id(id)).map(|t| format!("{:?}", t.info_hash()));
        let f = async {
            if delete_files { self.api.api_torrent_action_delete(Self::id(id)).await } else { self.api.api_torrent_action_forget(Self::id(id)).await }
        };
        self.rt.block_on(f).map_err(err)?;
        if let Some(hash) = hash {
            self.announces.clear(&hash);
        }
        Ok(())
    }

    fn set_files(&self, id: u64, only: &[usize]) -> anyhow::Result<()> {
        let set: HashSet<usize> = only.iter().copied().collect();
        self.rt.block_on(self.api.api_torrent_action_update_only_files(Self::id(id), &set)).map(|_| ()).map_err(err)
    }

    fn set_limits(&self, down: Option<u64>, up: Option<u64>) {
        let nz = |v: Option<u64>| v.and_then(|b| NonZeroU32::new(b.min(u32::MAX as u64) as u32));
        let l = &self.api.session().ratelimits;
        l.set_download_bps(nz(down));
        l.set_upload_bps(nz(up));
    }
}

/// An app opened from Finder may hold 256 files open, and librqbit keeps every file of every
/// torrent open besides a socket for each peer: a few large torrents use them all, and the next
/// one fails partway through making its files. The limit is raised as far as the system allows.
/// Returns the limit now in force.
#[cfg(unix)]
fn raise_open_file_limit() -> libc::rlim_t {
    // SAFETY: getrlimit and setrlimit only read and write the struct passed to them.
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) != 0 {
            return 0;
        }
        // macOS refuses a soft limit above kern.maxfilesperproc, and so above "unlimited";
        // OPEN_MAX is the value it has always taken.
        #[cfg(target_os = "macos")]
        let tries = [l.rlim_max.min(max_files_per_proc().unwrap_or(10240)), l.rlim_max.min(10240)];
        #[cfg(not(target_os = "macos"))]
        let tries = [l.rlim_max];
        for want in tries {
            if want > l.rlim_cur && libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: want, rlim_max: l.rlim_max }) == 0 {
                return want;
            }
        }
        l.rlim_cur
    }
}

#[cfg(not(unix))]
fn raise_open_file_limit() -> u64 {
    0
}

#[cfg(target_os = "macos")]
fn max_files_per_proc() -> Option<libc::rlim_t> {
    let mut v: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated and `v` is as big as `len` says.
    let r = unsafe { libc::sysctlbyname(c"kern.maxfilesperproc".as_ptr(), (&raw mut v).cast(), &mut len, std::ptr::null_mut(), 0) };
    (r == 0 && v > 0).then_some(v as libc::rlim_t)
}

/// The folder a torrent of several files gets inside a chosen one: its own name, as librqbit
/// names it in the session's folder, or its info hash when the name would climb out.
fn own_folder(name: Option<&str>, hash: &str) -> String {
    match name {
        Some(n) if !n.is_empty() && !n.contains(['/', '\\']) && n != "." && n != ".." => n.to_owned(),
        _ => hash.to_owned(),
    }
}

/// A torrent's real files. BEP 47 padding files (`.pad/<len>`, attribute `p`) only align the
/// next file to a piece and are never written, so they are left out. Each file keeps its
/// metainfo index, which librqbit's file selection and progress go by.
fn visible_files(files: Vec<TorrentDetailsResponseFile>, progress: &[u64]) -> Vec<FileEntry> {
    files
        .into_iter()
        .enumerate()
        .filter(|(_, f)| !f.attributes.padding)
        .map(|(index, f)| FileEntry { index, path: f.components.join("/"), size: f.length, done: progress.get(index).copied().unwrap_or(0), included: f.included })
        .collect()
}

/// A torrent's size and verified bytes, over the real files it downloads. librqbit counts whole
/// pieces, so the padding that shares a piece with the end of a file would count too. `files`
/// is each file's length and whether it is padding, `progress` each file's verified bytes, and
/// `fallback` librqbit's own total and progress, scaled down while there is no per-file
/// progress (checking).
fn real_bytes(files: &[(u64, bool)], only: Option<&[usize]>, progress: &[u64], fallback: (u64, u64)) -> (u64, u64) {
    let mut wanted = vec![only.is_none(); files.len()];
    for &i in only.unwrap_or_default() {
        if let Some(w) = wanted.get_mut(i) {
            *w = true;
        }
    }
    let selected = || files.iter().enumerate().filter(|&(i, &(_, padding))| wanted[i] && !padding);
    let size = selected().map(|(_, (len, _))| len).sum();
    let done = if progress.len() == files.len() {
        selected().map(|(i, (len, _))| progress[i].min(*len)).sum()
    } else {
        let (total, checked) = fallback;
        (checked as u128 * size as u128).checked_div(total as u128).map_or(0, |d| (d as u64).min(size))
    };
    (size, done)
}

/// The `tr` parameters of a magnet link.
/// How long a magnet (or a link to a .torrent) may take to turn into a torrent before the add
/// gives up. A live swarm answers in seconds; this is generous for a slow one.
const LOOKUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

fn not_found(source: &str, limit: std::time::Duration) -> anyhow::Error {
    let what = match source.starts_with("magnet:") {
        true => "no peer sent its details",
        false => "the download didn't finish",
    };
    anyhow::anyhow!("{what} in {}s; it may be dead, or its trackers unreachable", limit.as_secs())
}

fn magnet_tracker_urls(magnet: &str) -> Vec<String> {
    let query = magnet.split_once('?').map(|(_, q)| q).unwrap_or("");
    url::form_urlencoded::parse(query.as_bytes()).filter(|(k, _)| k == "tr").map(|(_, v)| v.into_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn peer(addr: &str, downloaded: u64, uploaded: u64) -> Peer {
        Peer { addr: addr.into(), client: String::new(), state: "live".into(), downloaded, uploaded, kind: "tcp".into(), down: 0, up: 0, pieces: 0, piece_ms: 0 }
    }

    #[test]
    fn padding_files_are_hidden_and_real_files_keep_their_index() {
        let file = |path: &[&str], padding: bool| TorrentDetailsResponseFile {
            name: path.join("/"),
            components: path.iter().map(|c| c.to_string()).collect(),
            length: 10,
            included: true,
            attributes: librqbit::FileDetailsAttrs { padding, ..Default::default() },
        };
        let files = vec![file(&["S1", "E1.mkv"], false), file(&[".pad", "6"], true), file(&["S1", "E2.mkv"], false), file(&[".pad", "3"], true)];
        let v = visible_files(files, &[1, 6, 3, 3]);
        assert_eq!(v.iter().map(|f| (f.index, f.path.as_str(), f.done)).collect::<Vec<_>>(), [(0, "S1/E1.mkv", 1), (2, "S1/E2.mkv", 3)]);
    }

    #[test]
    fn size_and_progress_leave_out_padding() {
        // Two 1000-byte files, each followed by 24 bytes of padding up to the piece.
        let files = [(1000, false), (24, true), (1000, false), (24, true)];
        // librqbit's piece-based figures count the padding: 2048 total.
        assert_eq!(real_bytes(&files, None, &[1000, 24, 400, 0], (2048, 1024)), (2000, 1400));
        assert_eq!(real_bytes(&files, Some(&[2]), &[1000, 24, 400, 0], (1024, 0)), (1000, 400));
        assert_eq!(real_bytes(&files, Some(&[]), &[0; 4], (0, 0)), (0, 0));
        // While checking there is no per-file progress: scale librqbit's own.
        assert_eq!(real_bytes(&files, None, &[], (2048, 1024)), (2000, 1000));
        assert_eq!(real_bytes(&files, None, &[], (0, 0)), (2000, 0));
    }

    #[test]
    fn peer_speeds_come_from_the_bytes_between_samples() {
        let samples = Mutex::default();
        let mut ps = [peer("a:1", 1_000, 100)];
        measure_peers(&samples, 1, &mut ps);
        assert_eq!((ps[0].down, ps[0].up), (0, 0), "one sample is no speed yet");
        // Pretend the first sample is a second old.
        samples.lock().unwrap().get_mut(&(1, "a:1".to_owned())).unwrap().at -= Duration::from_secs(1);
        let mut ps = [peer("a:1", 501_000, 50_100), peer("b:2", 7, 7)];
        measure_peers(&samples, 1, &mut ps);
        assert!((490_000..=500_000).contains(&ps[0].down), "{}", ps[0].down);
        assert!((49_000..=50_000).contains(&ps[0].up), "{}", ps[0].up);
        // Straight after, the speed holds rather than reading as a stall.
        let mut again = [peer("a:1", 501_000, 50_100)];
        measure_peers(&samples, 1, &mut again);
        assert_eq!(again[0].down, ps[0].down);
        // Another torrent's peers replace these.
        measure_peers(&samples, 2, &mut [peer("c:3", 0, 0)]);
        assert_eq!(samples.lock().unwrap().len(), 1);
    }

    fn wait_complete(e: &RqbitEngine, id: u64) -> Torrent {
        let start = Instant::now();
        loop {
            if let Some(t) = e.snapshot(None).torrents.into_iter().find(|t| t.id == id)
                && t.finished()
                && t.state != TorrentState::Checking
            {
                return t;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "#{id} never finished checking");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn loopback_trackers_report_real_announces_without_exposing_passkeys() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, UdpSocket};
        use crate::TrackerStatus::*;

        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("dl");
        let e = RqbitEngine::start(RqbitOptions { download_dir: data.clone(), state_dir: root.path().join("state"), listen_port: 0, dht: false }).unwrap();
        let file = data.join("payload.bin");
        std::fs::write(&file, vec![1u8; 16384]).unwrap();
        let tf = root.path().join("payload.torrent");
        let (http, udp) = e.rt.block_on(async {
            let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = http.local_addr().unwrap();
            let trackers = vec![format!("http://{addr}/ok?passkey=secret"), format!("http://{addr}/failed"), format!("udp://{}/announce", udp.local_addr().unwrap())];
            let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
            let made = librqbit::create_torrent(&file, librqbit::CreateTorrentOptions { trackers, ..Default::default() }, &spawner).await.unwrap();
            std::fs::write(&tf, made.as_bytes().unwrap()).unwrap();
            (http, udp)
        });
        let id = e.add(tf.to_str().unwrap(), false, Some(data.to_str().unwrap()), &[]).unwrap();
        let detail = || e.snapshot(Some(id)).detail.unwrap();
        assert_eq!(detail().trackers.len(), 3);
        assert!(detail().trackers.iter().all(|t| t.status == Waiting));
        e.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(8), async {
                for _ in 0..2 {
                    let (mut stream, _) = http.accept().await.unwrap();
                    let mut lines = BufReader::new(&mut stream).lines();
                    let request = lines.next_line().await.unwrap().unwrap();
                    assert!(request.starts_with("GET /") && request.contains("info_hash="));
                    while lines.next_line().await.unwrap().is_some_and(|line| !line.is_empty()) {}
                    let body = if request.starts_with("GET /ok") { "d8:intervali600e5:peers0:e" } else { "d14:failure reason6:deniede" };
                    let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
                // BEP 15 connect and announce. Echo action and transaction ID, return zero peers.
                for len in [16, 20] {
                    let mut request = [0; 128];
                    let (_, addr) = udp.recv_from(&mut request).await.unwrap();
                    let mut response = vec![0; len];
                    response[..8].copy_from_slice(&request[8..16]);
                    response[8..12].copy_from_slice(&600u32.to_be_bytes());
                    udp.send_to(&response, addr).await.unwrap();
                }
                while detail().trackers.iter().any(|t| t.status == Waiting) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.expect("librqbit did not report all loopback announce results");
        });
        let d = detail();
        assert_eq!(d.tracker_summary(), "3 trackers · 2 active · 1 inactive · 0 waiting");
        assert!(d.trackers.iter().any(|t| t.protocol == "udp" && t.status == Active));
        assert!(!serde_json::to_string(&d).unwrap().contains("secret"));
        e.pause(id).unwrap();
        assert!(detail().trackers.iter().all(|t| t.status == Inactive));
        e.resume(id).unwrap();
        assert!(detail().trackers.iter().all(|t| t.status == Waiting));
    }

    #[test]
    fn a_magnet_nobody_answers_for_fails_instead_of_waiting_forever() {
        let root = tempfile::tempdir().unwrap();
        let mut e = RqbitEngine::start(RqbitOptions { download_dir: root.path().join("dl"), state_dir: root.path().join("state"), listen_port: 0, dht: false }).unwrap();
        e.lookup_limit = Duration::from_secs(2);
        // Its only tracker is a closed port, so no peer ever turns up to send the metadata.
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Gone&tr=http%3A%2F%2F127.0.0.1%3A1%2Fannounce";
        let started = Instant::now();
        let err = e.add(magnet, false, None, &[]).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10), "gave up in {:?}", started.elapsed());
        assert!(format!("{err:#}").contains("no peer sent its details in 2s"), "{err:#}");
        // The chosen-folder path looks it up first, and gives up the same way.
        assert!(e.add(magnet, false, Some(root.path().join("x").to_str().unwrap()), &[]).is_err());
        assert!(e.snapshot(None).torrents.is_empty(), "nothing half-added is left behind");
    }

    #[test]
    fn a_chosen_folder_gets_a_folder_per_torrent_of_several_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src").join("Some Album");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("one.flac"), vec![1u8; 300 << 10]).unwrap();
        std::fs::write(src.join("two.flac"), vec![2u8; 300 << 10]).unwrap();
        let single = root.join("src").join("film.mkv");
        std::fs::write(&single, vec![3u8; 300 << 10]).unwrap();
        let e = RqbitEngine::start(RqbitOptions { download_dir: root.join("dl"), state_dir: root.join("state"), listen_port: 0, dht: false }).unwrap();
        let make = |path: &std::path::Path, out: &str| {
            let t = e
                .rt
                .block_on(async {
                    let spawner = librqbit::spawn_utils::BlockingSpawner::new(2);
                    librqbit::create_torrent(path, librqbit::CreateTorrentOptions { name: None, trackers: vec![], piece_length: Some(256 << 10) }, &spawner).await
                })
                .unwrap();
            let f = root.join(out);
            std::fs::write(&f, t.as_bytes().unwrap()).unwrap();
            f
        };
        let (album, film) = (make(&src, "album.torrent"), make(&single, "film.torrent"));
        let chosen = root.join("chosen");
        std::fs::create_dir_all(&chosen).unwrap();
        let save_path = |id: u64| e.snapshot(None).torrents.into_iter().find(|t| t.id == id).unwrap().save_path;

        let a = e.add(album.to_str().unwrap(), true, Some(chosen.to_str().unwrap()), &[]).unwrap();
        assert_eq!(save_path(a), chosen.join("Some Album").display().to_string());
        let f = e.add(film.to_str().unwrap(), true, Some(chosen.to_str().unwrap()), &[]).unwrap();
        assert_eq!(save_path(f), chosen.display().to_string(), "a single file goes in the folder itself");
    }

    /// A real librqbit session on a torrent made here (it looks up tracker names):
    /// `cargo test -p torrz-core trackers_are_added -- --ignored`.
    #[test]
    #[ignore]
    fn trackers_are_added_by_adding_it_again_with_its_files_and_resume_data() {
        let root = std::env::temp_dir().join(format!("torrz-rqbit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("dl");
        std::fs::create_dir_all(&data).unwrap();
        let file = data.join("payload.bin");
        std::fs::write(&file, (0..8u32 << 20).map(|i| i.wrapping_mul(2654435761) as u8).collect::<Vec<u8>>()).unwrap();
        let e = RqbitEngine::start(RqbitOptions { download_dir: data.clone(), state_dir: root.join("state"), listen_port: 0, dht: false }).unwrap();
        let made = e
            .rt
            .block_on(async {
                let spawner = librqbit::spawn_utils::BlockingSpawner::new(4);
                librqbit::create_torrent(&file, librqbit::CreateTorrentOptions { name: None, trackers: vec!["udp://one.example:6969/announce".into()], piece_length: Some(256 << 10) }, &spawner).await
            })
            .unwrap();
        let tf = root.join("payload.torrent");
        std::fs::write(&tf, made.as_bytes().unwrap()).unwrap();

        let id = e.add(tf.to_str().unwrap(), false, Some(data.to_str().unwrap()), &[]).unwrap();
        let before = wait_complete(&e, id);
        assert_eq!(before.trackers, ["one.example"]);
        assert!(!before.private);
        let bitv = e.session_dir.join(format!("{}.bitv", before.hash));
        assert!(bitv.exists(), "librqbit keeps resume data at {}", bitv.display());

        let (now, added) = e.add_trackers(id, &["udp://two.example:1337/announce".into(), "udp://one.example:6969/announce".into()]).unwrap();
        assert_eq!(added, 1, "only the tracker it lacked");
        let after = wait_complete(&e, now);
        assert_eq!((after.hash.as_str(), after.done, after.trackers.clone()), (before.hash.as_str(), before.size, vec!["one.example".to_owned(), "two.example".to_owned()]));
        assert!(bitv.exists(), "its resume data is still there");
        assert_eq!(e.add_trackers(now, &["udp://two.example:1337/announce".into()]).unwrap(), (now, 0), "nothing new: left alone");
        let _ = std::fs::remove_dir_all(&root);
    }
}
