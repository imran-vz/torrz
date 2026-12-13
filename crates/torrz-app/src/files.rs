//! The Files tab's tree: a torrent's flat file list (`Season 1/S01E02.mkv`, …) folded into its
//! folders, folders first and each level in natural order, so `Season 10` follows `Season 9`.

use std::cmp::Ordering;

use torrz_core::FileEntry;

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

    pub fn build(files: &'a [FileEntry]) -> Folder<'a> {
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
        root.finish();
        root
    }

    /// Sorts each level and adds up what is under each folder.
    fn finish(&mut self) {
        self.folders.sort_by(|a, b| natural(&a.name, &b.name));
        self.files.sort_by(|a, b| natural(file_name(a), file_name(b)));
        for f in &mut self.folders {
            f.finish();
        }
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

    /// The indices of every file under it.
    pub fn indices(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.files.iter().map(|f| f.index).collect();
        for f in &self.folders {
            v.extend(f.indices());
        }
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
        let t = Folder::build(&files);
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
        let t = Folder::build(&one);
        assert!(t.opens_alone());
        assert_eq!(t.find("Show").map(|(f, open)| (f.count, open)), Some((2, true)));
        let two = vec![file(0, "A/a.mkv", 1, true), file(1, "B/b.mkv", 1, true)];
        let t = Folder::build(&two);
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
