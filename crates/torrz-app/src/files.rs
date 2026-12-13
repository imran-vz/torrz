//! The Files tab's tree: a torrent's flat file list (`Season 1/S01E02.mkv`, …) folded into its
//! folders, folders first and each level in natural order, so `Season 10` follows `Season 9`.

use std::cmp::Ordering;

use torrz_core::FileEntry;
use torrz_core::command::FileColumn;

/// Rows in display order. Only the rows inside the scroll viewport become Rune elements.
pub enum FileRow {
    File { index: usize, depth: usize },
    Folder(FolderRow),
}

pub struct FolderRow {
    pub path: String,
    pub depth: usize,
    pub open: bool,
    pub indices: Vec<usize>,
    pub included: usize,
    pub size: u64,
    pub progress: f64,
}

impl FileRow {
    pub fn key(&self) -> String {
        match self {
            Self::Folder(f) => format!("folder-{}", f.path),
            Self::File { index, .. } => format!("file-{index}"),
        }
    }
}

pub fn progress(done: u64, size: u64) -> f64 {
    if size == 0 { 1.0 } else { (done as f64 / size as f64).min(1.0) }
}

#[derive(Clone, Copy, Default)]
pub struct FileSort {
    pub column: FileColumn,
    pub desc: bool,
}

impl FileSort {
    fn cmp(self, a: (&str, u64, f64), b: (&str, u64, f64)) -> Ordering {
        let primary = match self.column {
            FileColumn::Name => natural(a.0, b.0),
            FileColumn::Size => a.1.cmp(&b.1),
            FileColumn::Progress => a.2.total_cmp(&b.2),
        };
        let order = if self.desc { primary.reverse() } else { primary };
        order.then_with(|| natural(a.0, b.0))
    }
}

pub struct Folder<'a> {
    pub name: String,
    /// Its path inside the torrent, `/`-separated; empty for the root.
    pub path: String,
    pub folders: Vec<Folder<'a>>,
    pub files: Vec<&'a FileEntry>,
    /// Totals over every file under it, at any depth.
    pub size: u64,
    pub done: u64,
    pub count: usize,
    /// How many of those files are downloaded (not skipped), and their size and progress.
    pub included: usize,
    pub included_size: u64,
    pub included_done: u64,
}

impl<'a> Folder<'a> {
    fn new(name: String, path: String) -> Folder<'a> {
        Folder { name, path, folders: Vec::new(), files: Vec::new(), size: 0, done: 0, count: 0, included: 0, included_size: 0, included_done: 0 }
    }

    pub fn build(files: &'a [FileEntry], sort: FileSort) -> Folder<'a> {
        let mut root = Folder::new(String::new(), String::new());
        for f in files {
            let parts: Vec<&str> = f.path.split('/').filter(|p| !p.is_empty()).collect();
            let mut at = &mut root;
            if let Some((_, dirs)) = parts.split_last() {
                for d in dirs {
                    let i = match at.folders.iter().position(|x| x.name == *d) {
                        Some(i) => i,
                        None => {
                            let path = if at.path.is_empty() { (*d).to_owned() } else { format!("{}/{d}", at.path) };
                            at.folders.push(Folder::new((*d).to_owned(), path));
                            at.folders.len() - 1
                        }
                    };
                    at = &mut at.folders[i];
                }
            }
            at.files.push(f);
        }
        root.finish(sort);
        root
    }

    fn progress(&self) -> f64 {
        if self.included > 0 {
            progress(self.included_done, self.included_size)
        } else {
            progress(self.done, self.size)
        }
    }

    /// Children's totals must be ready before their parent sorts by size or progress.
    fn finish(&mut self, sort: FileSort) {
        for f in &mut self.folders {
            f.finish(sort);
        }
        self.folders.sort_by(|a, b| sort.cmp((&a.name, a.size, a.progress()), (&b.name, b.size, b.progress())));
        self.files.sort_by(|a, b| sort.cmp((file_name(a), a.size, progress(a.done, a.size)), (file_name(b), b.size, progress(b.done, b.size))));
        for f in &self.files {
            self.size += f.size;
            self.done += f.done;
            self.count += 1;
            if f.included {
                self.included += 1;
                self.included_size += f.size;
                self.included_done += f.done;
            }
        }
        for f in &self.folders {
            self.size += f.size;
            self.done += f.done;
            self.count += f.count;
            self.included += f.included;
            self.included_size += f.included_size;
            self.included_done += f.included_done;
        }
    }

    pub fn rows(&self, depth: usize, is_open: &impl Fn(&str, bool) -> bool, out: &mut Vec<FileRow>) {
        for f in &self.folders {
            let open = is_open(&f.path, self.opens_alone());
            out.push(FileRow::Folder(FolderRow {
                path: f.path.clone(), depth, open, indices: f.indices(),
                included: f.included, size: f.size, progress: f.progress(),
            }));
            if open {
                f.rows(depth + 1, is_open, out);
            }
        }
        out.extend(self.files.iter().map(|f| FileRow::File { index: f.index, depth }));
    }

    /// The indices of every file under it.
    pub fn indices(&self) -> Vec<usize> {
        fn collect(folder: &Folder, indices: &mut Vec<usize>) {
            indices.extend(folder.files.iter().map(|f| f.index));
            for child in &folder.folders {
                collect(child, indices);
            }
        }
        let mut v = Vec::with_capacity(self.count);
        collect(self, &mut v);
        v.sort_unstable();
        v
    }

    /// Whether its folders start unfolded: one that is all its parent holds hides nothing worth
    /// choosing between, so it opens by itself.
    pub fn opens_alone(&self) -> bool {
        self.folders.len() == 1 && self.files.is_empty()
    }

    /// The folder at `path`, and whether it starts unfolded.
    pub fn find(&self, path: &str) -> Option<(&Folder<'a>, bool)> {
        let mut at = self;
        let mut alone = false;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            alone = at.opens_alone();
            at = at.folders.iter().find(|f| f.name == part)?;
        }
        (!at.path.is_empty()).then_some((at, alone))
    }
}

/// The last part of a file's path: what the tree shows under its folder.
pub fn file_name(f: &FileEntry) -> &str {
    f.path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(&f.path)
}

/// Compares names as people count: runs of digits by their value, the rest without case.
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    let digits = |it: &mut std::iter::Peekable<std::str::Chars>| {
        let mut s = String::new();
        while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
            s.push(c);
        }
        s
    };
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let (n, m) = (digits(&mut x), digits(&mut y));
                let (n, m) = (n.trim_start_matches('0'), m.trim_start_matches('0'));
                let o = n.len().cmp(&m.len()).then_with(|| n.cmp(m));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(index: usize, path: &str, size: u64, included: bool) -> FileEntry {
        FileEntry { index, path: path.into(), size, done: size / 2, included }
    }

    #[test]
    fn a_flat_list_folds_into_folders_first_in_natural_order() {
        let files = vec![
            file(0, "Season 10/S10E01.mkv", 100, true),
            file(1, "Season 2/S02E10.mkv", 100, true),
            file(2, "Season 2/S02E9.mkv", 100, false),
            file(3, "notes.txt", 10, true),
            file(4, "Season 2/Extras/Bloopers.mkv", 40, true),
        ];
        let t = Folder::build(&files, FileSort::default());
        assert_eq!(t.folders.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["Season 2", "Season 10"]);
        assert_eq!(t.files.iter().map(|f| f.index).collect::<Vec<_>>(), [3]);
        let s2 = &t.folders[0];
        assert_eq!((s2.path.as_str(), s2.count, s2.included, s2.size, s2.included_size), ("Season 2", 3, 2, 240, 140));
        assert_eq!(s2.files.iter().map(|f| file_name(f)).collect::<Vec<_>>(), ["S02E9.mkv", "S02E10.mkv"]);
        assert_eq!(s2.folders[0].path, "Season 2/Extras");
        assert_eq!(s2.indices(), [1, 2, 4]);
        assert_eq!((t.count, t.size), (5, 350));
    }

    #[test]
    fn a_folder_alone_in_its_parent_starts_unfolded() {
        let one = vec![file(0, "Show/a.mkv", 1, true), file(1, "Show/b.mkv", 1, true)];
        let t = Folder::build(&one, FileSort::default());
        assert!(t.opens_alone());
        assert_eq!(t.find("Show").map(|(f, open)| (f.count, open)), Some((2, true)));
        let two = vec![file(0, "A/a.mkv", 1, true), file(1, "B/b.mkv", 1, true)];
        let t = Folder::build(&two, FileSort::default());
        assert_eq!(t.find("B").map(|(_, open)| open), Some(false));
        assert!(t.find("C").is_none() && t.find("").is_none() && t.find("A/a.mkv").is_none());
    }

    #[test]
    fn names_compare_as_people_count() {
        let mut v = ["ep10", "Ep2", "ep1", "ep02b", "ep02a", "b", "A"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["A", "b", "ep1", "Ep2", "ep02a", "ep02b", "ep10"]);
    }
}
