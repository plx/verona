//! The one walk over the symbolic links in a path (#869).
//!
//! A path can go through several symbolic links before it reaches its file.
//! [`LinkWalk`] follows them one at a time, as the operating system does, and
//! reports each [`Hop`]. It does no I/O. Its caller looks at each entry the
//! walk asks about and says where it points, so the same walk serves a caller
//! that reads the local disk and one that reads an execution environment.
//!
//! # Rules
//!
//! - A policy that decides whether a tool may touch a path checks every hop,
//!   not only the path as spelled and the file it finally leads to. Otherwise
//!   a link to a link inside a place the policy guards, which leads back out,
//!   takes the tool through that place unchecked.
//! - Every path policy drives this walk. None follows links by itself.
//! - A policy refuses a path that ends in [`TooManyLinks`], since it cannot
//!   check every hop.
//! - Such a check is a guardrail for Verona's own tools, not a security
//!   boundary. It sees the links as they are during the walk. Confining what
//!   a process reaches is the sandbox's job.

use std::path::{Component, Path, PathBuf};

/// The most symbolic links a [`LinkWalk`] follows in one path, the limit
/// Linux sets.
pub const MAX_LINK_HOPS: usize = 40;

/// Follows the symbolic links in one path, one at a time.
///
/// Ask for the next [`entry`](Self::entry), look at it, and report what is
/// there with [`found`](Self::found), until no entry is left. Stop early at
/// an entry that is missing or that cannot be read: nothing below it is a
/// link that a file operation could follow. Then [`finish`](Self::finish).
///
/// ```
/// use std::path::{Path, PathBuf};
/// use verona_types::links::{HopKind, LinkWalk};
///
/// // `/work/notes` is a link to `docs/notes`, and nothing else is a link.
/// let read_link = |entry: &Path| (entry == Path::new("/work/notes")).then(|| "docs/notes".into());
///
/// let mut walk = LinkWalk::new(Path::new("/work/notes/today.md"), Some(Path::new("/work")));
/// while let Some(entry) = walk.entry() {
///     let target: Option<PathBuf> = read_link(entry);
///     walk.found(target)?;
/// }
/// let hops: Vec<_> = walk.finish().hops.into_iter().map(|hop| (hop.kind, hop.path)).collect();
/// assert_eq!(
///     hops,
///     [
///         (HopKind::Spelled, PathBuf::from("/work/notes/today.md")),
///         (HopKind::Link, PathBuf::from("/work/notes")),
///         (HopKind::Target, PathBuf::from("/work/docs/notes")),
///         (HopKind::Final, PathBuf::from("/work/docs/notes/today.md")),
///     ]
/// );
/// # Ok::<(), verona_types::links::TooManyLinks>(())
/// ```
#[derive(Debug, Clone)]
pub struct LinkWalk {
    hops: Vec<Hop>,
    /// The part of the path walked so far, which has no links in it.
    walked: PathBuf,
    /// The entry the walk asked about and has no answer for yet.
    entry: Option<PathBuf>,
    /// The part still to walk, below `entry` when there is one.
    rest: PathBuf,
    /// How many links the walk has followed.
    links: usize,
}

impl LinkWalk {
    /// Starts a walk over `path`, which must be absolute.
    ///
    /// The walk starts below `root` when `path` lies in it, and takes `root`
    /// as it is: it must be canonical, so that no link in it is missed.
    /// Without a root that holds the path, the walk starts at the top of the
    /// file system.
    #[must_use]
    pub fn new(path: &Path, root: Option<&Path>) -> Self {
        let (walked, rest) = root
            .and_then(|root| Some((root, path.strip_prefix(root).ok()?)))
            .unwrap_or((Path::new(""), path));
        Self {
            hops: vec![Hop {
                path: join(Path::new(""), path),
                kind: HopKind::Spelled,
                rest: PathBuf::new(),
            }],
            walked: walked.to_path_buf(),
            entry: None,
            rest: rest.to_path_buf(),
            links: 0,
        }
    }

    /// The next entry to look at, or `None` once the whole path is walked.
    ///
    /// The entry is an absolute path with no links above its last component.
    /// It is the same one until [`found`](Self::found) answers it.
    pub fn entry(&mut self) -> Option<&Path> {
        while self.entry.is_none() {
            let rest = std::mem::take(&mut self.rest);
            let mut components = rest.components();
            let component = components.next()?;
            self.rest = components.as_path().to_path_buf();
            if let Component::Normal(name) = component {
                self.entry = Some(self.walked.join(name));
            } else {
                step(&mut self.walked, component);
            }
        }
        self.entry.as_deref()
    }

    /// The part of the path below the last [`entry`](Self::entry), as spelled.
    ///
    /// The walk takes a `..` in it whatever the entry is, while the operating
    /// system refuses one below a file. A caller that can tell the two apart
    /// should refuse it too.
    #[must_use]
    pub fn rest(&self) -> &Path {
        &self.rest
    }

    /// Answers the last [`entry`](Self::entry): `target` is where it points,
    /// as the link stores it, or `None` when it is not a symbolic link.
    ///
    /// # Errors
    ///
    /// Returns [`TooManyLinks`] when `target` is one link more than
    /// [`MAX_LINK_HOPS`]. The entry then stays without an answer, so
    /// [`finish`](Self::finish) gives the hops up to that link, as if nothing
    /// were there. A policy can use them to word its refusal, and never to
    /// allow the path.
    pub fn found(&mut self, target: Option<PathBuf>) -> Result<(), TooManyLinks> {
        if target.is_some() && self.links == MAX_LINK_HOPS {
            return Err(TooManyLinks);
        }
        let Some(entry) = self.entry.take() else {
            return Ok(());
        };
        let Some(target) = target else {
            self.walked = entry;
            return Ok(());
        };
        self.links += 1;
        let below = std::mem::take(&mut self.rest);
        let pointed = join(&self.walked, &target);
        self.rest = append(target, &below);
        self.hops.extend([
            Hop {
                path: entry,
                kind: HopKind::Link,
                rest: below.clone(),
            },
            Hop {
                path: pointed,
                kind: HopKind::Target,
                rest: below,
            },
        ]);
        Ok(())
    }

    /// Ends the walk. An entry without an answer counts as missing, with all
    /// that is below it.
    #[must_use]
    pub fn finish(self) -> Walked {
        let Self {
            mut hops,
            walked,
            entry,
            rest,
            ..
        } = self;
        let missing = match entry.as_deref().and_then(Path::file_name) {
            Some(name) => append(PathBuf::from(name), &rest),
            None => rest,
        };
        hops.push(Hop {
            path: join(&walked, &missing),
            kind: HopKind::Final,
            rest: PathBuf::new(),
        });
        Walked {
            hops,
            existing: walked,
            missing,
        }
    }
}

/// What a [`LinkWalk`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walked {
    /// Every hop, in order. The first is the path as spelled and the last is
    /// where it leads. Several can share a path, as those two do for a path
    /// without links.
    pub hops: Vec<Hop>,
    /// The part of the path the walk found, with no links in it.
    pub existing: PathBuf,
    /// The part from the first missing entry on, as spelled. It is empty when
    /// the whole path was found.
    pub missing: PathBuf,
}

/// One path that resolving a path passes through, as a [`LinkWalk`] reports
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hop {
    /// The path, absolute, with `.` and `..` resolved lexically. It need not
    /// exist, and it can lie outside every root.
    pub path: PathBuf,
    /// What the path is to the resolution.
    pub kind: HopKind,
    /// The part of the path that goes on below this hop, as spelled. It is
    /// empty at the end of the path. Only a [`HopKind::Link`] or
    /// [`HopKind::Target`] hop can have one, which makes it a directory on
    /// the way.
    pub rest: PathBuf,
}

impl Hop {
    /// Whether to check the hop as a directory, given whether the whole
    /// path names one. Rules such as gitignore patterns that end in `/` need
    /// to know.
    #[must_use]
    pub fn is_dir(&self, path_is_dir: bool) -> bool {
        path_is_dir || !self.rest.as_os_str().is_empty()
    }

    /// The names this hop gives the file at the end of the path, with `.` and
    /// `..` resolved lexically. A policy that matches patterns against paths
    /// checks each of them.
    ///
    /// The first is the hop's path with the rest of the path below it. When
    /// the rest climbs back out of the hop with `..`, that name no longer
    /// shows the hop, so the hop's own path is the second.
    pub fn names(&self) -> impl Iterator<Item = PathBuf> {
        let whole = join(&self.path, &self.rest);
        let climbed = (!whole.starts_with(&self.path)).then(|| self.path.clone());
        std::iter::once(whole).chain(climbed)
    }
}

/// What a [`Hop`] is to the resolution of a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HopKind {
    /// The path as spelled. It is always the first hop.
    Spelled,
    /// A symbolic link the walk met and followed, where the link itself is.
    Link,
    /// Where a link points: its target, read relative to the link's
    /// directory. It follows the link's own hop.
    Target,
    /// Where the path leads once every link is followed. It is always the
    /// last hop.
    Final,
}

/// A [`LinkWalk`] gave up after [`MAX_LINK_HOPS`] symbolic links: the path
/// goes through a loop of links, or a chain too long to follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("too many levels of symbolic links")]
pub struct TooManyLinks;

/// Takes one step from `at`, an absolute path. When `at` has no links in it,
/// its lexical parent is the real one, so this is what the operating system
/// does for `..`.
fn step(at: &mut PathBuf, component: Component<'_>) {
    match component {
        Component::CurDir => {}
        Component::ParentDir => {
            at.pop();
        }
        Component::Prefix(_) | Component::RootDir | Component::Normal(_) => at.push(component),
    }
}

/// Reads `path` from the directory `base`, one step at a time.
fn join(base: &Path, path: &Path) -> PathBuf {
    let mut joined = base.to_path_buf();
    for component in path.components() {
        step(&mut joined, component);
    }
    joined
}

/// `path` with `below` appended as it is, or `path` alone when nothing is
/// below it. A plain [`Path::join`] would add a trailing separator then.
fn append(path: PathBuf, below: &Path) -> PathBuf {
    if below.as_os_str().is_empty() {
        path
    } else {
        path.join(below)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Walks `path` over a made-up file system: `links` maps each link to its
    /// target, `missing` lists the entries that are not there, and everything
    /// else exists.
    fn walk(
        path: &str,
        root: Option<&str>,
        links: &[(&str, &str)],
        missing: &[&str],
    ) -> Result<Walked, TooManyLinks> {
        let links: BTreeMap<_, _> = links.iter().copied().collect();
        let mut walk = LinkWalk::new(Path::new(path), root.map(Path::new));
        while let Some(entry) = walk.entry() {
            let entry = entry.to_str().expect("UTF-8");
            if missing.contains(&entry) {
                break;
            }
            let target = links.get(entry).map(PathBuf::from);
            walk.found(target)?;
        }
        Ok(walk.finish())
    }

    fn hop(path: &str, kind: HopKind, rest: &str) -> Hop {
        Hop {
            path: path.into(),
            kind,
            rest: rest.into(),
        }
    }

    fn names(walked: &Walked) -> Vec<String> {
        walked
            .hops
            .iter()
            .flat_map(Hop::names)
            .map(|name| name.display().to_string())
            .collect()
    }

    #[test]
    fn a_path_without_links_has_its_two_ends() {
        let walked = walk("/ws/src/main.rs", Some("/ws"), &[], &[]).expect("walks");
        assert_eq!(
            walked,
            Walked {
                hops: vec![
                    hop("/ws/src/main.rs", HopKind::Spelled, ""),
                    hop("/ws/src/main.rs", HopKind::Final, ""),
                ],
                existing: "/ws/src/main.rs".into(),
                missing: PathBuf::new(),
            }
        );
        for top in ["/", "/ws"] {
            let walked = walk(top, Some("/ws"), &[], &[]).expect("walks");
            assert_eq!(walked.existing, Path::new(top));
            assert_eq!(walked.hops.len(), 2);
        }
    }

    #[test]
    fn each_link_adds_where_it_is_and_where_it_points() {
        let links = [("/ws/a", "b/./c"), ("/ws/b/c", "../../elsewhere/d")];
        let walked = walk("/ws/a/f", Some("/ws"), &links, &[]).expect("walks");
        assert_eq!(
            walked.hops,
            [
                hop("/ws/a/f", HopKind::Spelled, ""),
                hop("/ws/a", HopKind::Link, "f"),
                hop("/ws/b/c", HopKind::Target, "f"),
                hop("/ws/b/c", HopKind::Link, "f"),
                hop("/elsewhere/d", HopKind::Target, "f"),
                hop("/elsewhere/d/f", HopKind::Final, ""),
            ]
        );
        assert_eq!(walked.existing, Path::new("/elsewhere/d/f"));
        assert_eq!(
            names(&walked),
            [
                "/ws/a/f",
                "/ws/a/f",
                "/ws/b/c/f",
                "/ws/b/c/f",
                "/elsewhere/d/f",
                "/elsewhere/d/f"
            ]
        );
    }

    /// The walk takes its root as it is, and reads every other link from the
    /// top of the file system.
    #[test]
    fn the_walk_starts_below_its_root() {
        let links = [("/alias", "/real")];
        let below = walk("/alias/ws/f", Some("/alias/ws"), &links, &[]).expect("walks");
        assert_eq!(below.existing, Path::new("/alias/ws/f"));
        for root in [None, Some("/elsewhere")] {
            let walked = walk("/alias/ws/f", root, &links, &[]).expect("walks");
            assert_eq!(walked.existing, Path::new("/real/ws/f"));
            assert_eq!(walked.hops[1], hop("/alias", HopKind::Link, "ws/f"));
        }
    }

    /// `..` leaves the directory a link leads to, not the one that holds the
    /// link, and goes no higher than the top.
    #[test]
    fn dot_dot_after_a_link_leaves_its_target() {
        let links = [
            ("/ws/link", "/guarded/deep/dir"),
            ("/ws/up", "link/../../f"),
        ];
        let walked = walk("/ws/up", Some("/ws"), &links, &[]).expect("walks");
        assert_eq!(walked.existing, Path::new("/guarded/f"));
        assert_eq!(
            names(&walked),
            [
                "/ws/up",
                "/ws/up",
                "/f",
                // The rest climbs out of the link and of its target, so each
                // of them is a name of its own.
                "/f",
                "/ws/link",
                "/guarded/f",
                "/guarded/deep/dir",
                "/guarded/f",
            ]
        );
        let top = walk("/ws/../../../f", Some("/ws"), &[], &[]).expect("walks");
        assert_eq!(top.existing, Path::new("/f"));
        assert_eq!(top.hops[0], hop("/f", HopKind::Spelled, ""));
    }

    #[test]
    fn the_rest_is_what_is_below_the_entry() {
        let mut walk = LinkWalk::new(Path::new("/ws/a/./../b/"), Some(Path::new("/ws")));
        assert_eq!(walk.entry(), Some(Path::new("/ws/a")));
        assert_eq!(walk.rest(), Path::new("../b"));
        walk.found(None).expect("no link");
        assert_eq!(walk.entry(), Some(Path::new("/ws/b")));
        assert_eq!(walk.rest(), Path::new(""));
    }

    #[test]
    fn a_missing_entry_ends_the_walk() {
        let links = [("/ws/link", "gone"), ("/ws/gone/new", "/never/read")];
        let walked = walk("/ws/link/new/../f", Some("/ws"), &links, &["/ws/gone"]).expect("walks");
        assert_eq!(walked.existing, Path::new("/ws"));
        assert_eq!(walked.missing, Path::new("gone/new/../f"));
        assert_eq!(
            walked.hops.last(),
            Some(&hop("/ws/gone/f", HopKind::Final, ""))
        );
    }

    #[test]
    fn the_walk_gives_up_after_the_limit() {
        let chain: Vec<_> = (0..=MAX_LINK_HOPS)
            .map(|n| (format!("/ws/hop-{}", n + 1), format!("hop-{n}")))
            .collect();
        let links: Vec<_> = chain
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let last = walk(&format!("/ws/hop-{MAX_LINK_HOPS}"), None, &links, &[]).expect("walks");
        assert_eq!(last.existing, Path::new("/ws/hop-0"));
        let over = format!("/ws/hop-{}", MAX_LINK_HOPS + 1);
        assert_eq!(walk(&over, None, &links, &[]), Err(TooManyLinks));

        let looped = [("/ws/a", "b"), ("/ws/b", "a")];
        assert_eq!(walk("/ws/a/f", None, &looped, &[]), Err(TooManyLinks));
    }

    #[test]
    fn a_walk_that_gave_up_ends_at_the_link_it_did_not_follow() {
        let mut walk = LinkWalk::new(Path::new("/ws/a/f"), Some(Path::new("/ws")));
        for n in 0..MAX_LINK_HOPS {
            assert!(walk.entry().is_some());
            let target = if n % 2 == 0 { "b" } else { "a" };
            assert_eq!(walk.found(Some(target.into())), Ok(()));
        }
        let entry = walk.entry().map(Path::to_path_buf);
        assert_eq!(entry.as_deref(), Some(Path::new("/ws/a")));
        assert_eq!(walk.found(Some("b".into())), Err(TooManyLinks));

        assert_eq!(walk.entry(), entry.as_deref());
        let walked = walk.finish();
        assert_eq!(walked.missing, Path::new("a/f"));
        // The path as spelled, a link and its target each time, and the end.
        assert_eq!(walked.hops.len(), 2 * MAX_LINK_HOPS + 2);
        let last = hop("/ws/a/f", HopKind::Final, "");
        assert_eq!(walked.hops.last(), Some(&last));
    }

    #[test]
    fn a_hop_with_more_below_it_is_a_directory() {
        assert!(hop("/ws/a", HopKind::Link, "f").is_dir(false));
        assert!(!hop("/ws/a", HopKind::Link, "").is_dir(false));
        assert!(hop("/ws/a", HopKind::Link, "").is_dir(true));
    }
}
