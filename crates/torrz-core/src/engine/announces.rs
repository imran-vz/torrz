//! librqbit merges all peer sources and exposes no announce results. Observe its existing
//! requests without probing trackers or sending extra announces. The span names and event
//! fields below belong to librqbit-tracker-comms 9.1.0. Check them against tracker_comms.rs
//! and run the loopback tracker test before changing that pin.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex};

use tracing::dispatcher::{self, Dispatch};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Level, Metadata};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::Registry;

use crate::model::{Torrent, TrackerEntry, TrackerStatus};

#[derive(Clone, Default)]
pub(super) struct Announces {
    seed: RandomState,
    monitors: Arc<Mutex<HashMap<Endpoint, Monitor>>>,
}

// Match the exact URL, including distinct paths on one host, without keeping passkeys.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Endpoint {
    torrent: u64,
    url: u64,
}

struct Monitor {
    span: Id,
    status: TrackerStatus,
    udp_success: bool,
}

impl Announces {
    /// Scope tracing to this engine's workers and the caller during startup and magnet resolution.
    pub fn configure(&self, builder: &mut tokio::runtime::Builder) -> Dispatch {
        thread_local! {
            static GUARD: RefCell<Option<dispatcher::DefaultGuard>> = const { RefCell::new(None) };
        }
        let dispatch = Dispatch::new(Registry::default().with(self.clone()));
        let worker = dispatch.clone();
        builder
            .on_thread_start(move || GUARD.with_borrow_mut(|g| *g = Some(dispatcher::set_default(&worker))))
            .on_thread_stop(|| GUARD.with_borrow_mut(|g| *g = None));
        dispatch
    }

    /// The old stream can outlive a pause or removal until its peer task is cancelled.
    pub fn clear(&self, info_hash: &str) {
        let torrent = self.seed.hash_one(info_hash);
        self.monitors.lock().unwrap_or_else(|e| e.into_inner()).retain(|key, _| key.torrent != torrent);
    }

    pub fn entries<'a>(&self, torrent: &Torrent, urls: impl Iterator<Item = &'a url::Url>) -> Vec<TrackerEntry> {
        let hash = self.seed.hash_one(&torrent.hash);
        let monitors = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries: Vec<_> = urls.filter_map(|url| {
            let key = Endpoint { torrent: hash, url: self.seed.hash_one(url.as_str()) };
            let status = if !torrent.state.running() || !matches!(url.scheme(), "http" | "https" | "udp") || (url.scheme() == "udp" && url.port().is_none()) {
                TrackerStatus::Inactive
            } else {
                monitors.get(&key).map_or(TrackerStatus::Waiting, |m| m.status)
            };
            Some(TrackerEntry { host: url.host_str()?.into(), protocol: url.scheme().into(), port: url.port_or_known_default(), status })
        }).collect();
        drop(monitors);
        entries.sort_by(|a, b| (&a.host, &a.protocol, a.port).cmp(&(&b.host, &b.protocol, b.port)));
        entries
    }
}

struct Fields<'a> {
    seed: &'a RandomState,
    torrent: Option<u64>,
    url: Option<u64>,
}

impl Visit for Fields<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "info_hash" => self.torrent = Some(self.seed.hash_one(format!("{value:?}"))),
            "tracker" => self.url = Some(self.seed.hash_one(format!("{value:?}"))),
            _ => {}
        }
    }
}

impl Layer<Registry> for Announces {
    fn enabled(&self, meta: &Metadata<'_>, _: Context<'_, Registry>) -> bool {
        meta.target() == "librqbit_tracker_comms::tracker_comms"
            && (meta.is_event() || matches!(meta.name(), "http_tracker" | "udp_tracker"))
    }

    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, Registry>) {
        let mut fields = Fields { seed: &self.seed, torrent: None, url: None };
        attrs.record(&mut fields);
        let (Some(torrent), Some(url), Some(span)) = (fields.torrent, fields.url, ctx.span(id)) else { return };
        let key = Endpoint { torrent, url };
        span.extensions_mut().insert(key);
        self.monitors.lock().unwrap_or_else(|e| e.into_inner()).insert(key, Monitor {
            span: id.clone(), status: TrackerStatus::Waiting, udp_success: false,
        });
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, Registry>) {
        let Some(span) = ctx.lookup_current() else { return };
        let Some(key) = span.extensions().get::<Endpoint>().copied() else { return };
        let mut monitors = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = monitors.get_mut(&key).filter(|m| m.span == span.id()) else { return };
        // Read metadata only. Failure messages can contain private URLs.
        let meta = event.metadata();
        let has = |name| meta.fields().field(name).is_some();
        if has("retry_in") {
            m.status = TrackerStatus::Inactive;
        } else if span.name() == "http_tracker" {
            // The sole non-retry DEBUG event here is sleep after a decoded HTTP response.
            if *meta.level() == Level::DEBUG && meta.fields().len() == 1 {
                m.status = TrackerStatus::Active;
            }
        } else if has("len") {
            // A successful UDP response, including an empty peer list.
            m.udp_success = true;
        } else if has("interval") {
            // UDP sleeps after both IPv4 and IPv6 finish. Success on either family counts.
            m.status = if std::mem::take(&mut m.udp_success) { TrackerStatus::Active } else { TrackerStatus::Inactive };
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, Registry>) {
        let Some(span) = ctx.span(&id) else { return };
        let Some(key) = span.extensions().get::<Endpoint>().copied() else { return };
        let mut monitors = self.monitors.lock().unwrap_or_else(|e| e.into_inner());
        // A quick pause/resume may start a replacement before the old monitor drops.
        if monitors.get(&key).is_some_and(|m| m.span == id) {
            monitors.remove(&key);
        }
    }
}
