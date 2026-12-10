//! Removal uses open directory handles; symlinks are unlinked, never entered.

use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt as _;

use super::*;

#[path = "agent_temp_gc/walk.rs"]
mod walk;
use walk::Walk;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CleanupIdentity {
    root: (u64, u64),
    leaf: (u64, u64),
    marker: MarkerStamp,
}

#[derive(Debug)]
pub enum CleanupClaim {
    Owned(Box<LeafCleanup>),
    Kept(&'static str),
}

/// An exact, pinned leaf and a bounded directory cursor. Keep the cursor only
/// as long as each batch can re-establish admission and ownership.
#[derive(Debug)]
pub struct LeafCleanup {
    root: PathBuf,
    parent: OwnedFd,
    name: String,
    leaf: OwnedFd,
    agent: AgentId,
    instance: String,
    identity: CleanupIdentity,
    phase: Phase,
    walk: Walk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Preflight,
    Remove,
    FinishEmpty,
}

impl LeafCleanup {
    /// A receipt may resume only the same directory and exact marker. A
    /// missing marker with a matching receipt permits only an empty rmdir.
    pub fn open(
        root: &Path,
        agent: AgentId,
        instance: &str,
        receipt: Option<CleanupIdentity>,
    ) -> io::Result<CleanupClaim> {
        let uid = rustix::process::geteuid().as_raw();
        let parent = match open_checked_root(root, instance, uid) {
            Err(error) if receipt.is_none() && error.kind() == io::ErrorKind::NotFound => {
                return Ok(CleanupClaim::Kept("missing"));
            }
            result => result?,
        };
        // An unavailable or replaced root says nothing about the saved leaf.
        let root_stat = rustix::fs::fstat(&parent)?;
        if receipt.is_some_and(|saved| saved.root != inode(&root_stat)) {
            return Err(io::Error::other(format!(
                "agent temp root identity changed at {}. Restore the original root before retrying cleanup",
                root.display()
            )));
        }
        if read_marker(&parent, root)? != instance {
            if receipt.is_some() {
                return Err(io::Error::other(format!(
                    "agent temp root {} no longer claims this instance. Verify the original root before retrying cleanup",
                    root.display()
                )));
            }
            return Ok(CleanupClaim::Kept("foreign instance"));
        }
        let name = leaf_name(agent);
        let leaf = match rustix::fs::openat(&parent, name.as_str(), DIR_FLAGS, Mode::empty()) {
            Ok(leaf) => leaf,
            Err(Errno::NOENT) => return Ok(CleanupClaim::Kept("missing")),
            Err(Errno::LOOP | Errno::NOTDIR | Errno::MLINK) => {
                return Ok(CleanupClaim::Kept("not a real directory"));
            }
            Err(error) => return Err(error.into()),
        };
        let path = root.join(&name);
        let (identity, phase) = match inspect_leaf(&root_stat, &leaf, &path, agent, receipt)? {
            Ok(claim) => claim,
            Err(reason) => return Ok(CleanupClaim::Kept(reason)),
        };
        debug_assert!(is_leaf_name(&name));
        debug_assert_eq!(path.parent(), Some(root));
        let walk = Walk::new(&leaf)?;
        Ok(CleanupClaim::Owned(Box::new(Self {
            root: root.to_owned(),
            parent,
            name,
            leaf,
            agent,
            instance: instance.to_owned(),
            identity,
            phase,
            walk,
        })))
    }

    pub fn identity(&self) -> CleanupIdentity {
        self.identity
    }

    /// At most one batch. The caller must check owner admission afresh and
    /// hold it until this call returns, even when resuming from a receipt.
    pub fn batch(&mut self, dry_run: bool) -> io::Result<Option<&'static str>> {
        if !self.recheck(dry_run)? {
            return Ok(Some("missing"));
        }
        if self.phase == Phase::FinishEmpty {
            return self.finish_empty(dry_run).map(Some);
        }
        let removing = self.phase == Phase::Remove;
        assert!(!removing || !dry_run, "a removal cursor cannot preview");
        match self.walk.batch(removing) {
            Ok(false) => return Ok(None),
            Ok(true) => {}
            Err(error) if dry_run && error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some("contents changed during preview"));
            }
            Err(error) => return Err(error),
        }
        debug_assert!(self.walk.is_finished());
        if dry_run {
            return Ok(Some("would_remove"));
        }
        if !removing {
            self.walk = Walk::new(&self.leaf)?;
            self.phase = Phase::Remove;
            return Ok(None);
        }
        self.finish()?;
        Ok(Some("removed"))
    }

    fn recheck(&self, allow_missing_leaf: bool) -> io::Result<bool> {
        debug_assert_eq!(self.name, leaf_name(self.agent));
        debug_assert_eq!(self.identity.root.0, self.identity.leaf.0);
        let uid = rustix::process::geteuid().as_raw();
        let path = self.root.join(&self.name);
        check_ancestors(&self.root, uid)?;
        same_directory(rustix::fs::CWD, &self.root, &self.parent)?;
        check_root(&self.root, &rustix::fs::fstat(&self.parent)?, uid)?;
        if read_marker(&self.parent, &self.root)? != self.instance {
            return Err(io::Error::other("agent temp instance claim changed"));
        }
        match same_directory(&self.parent, self.name.as_str(), &self.leaf) {
            Err(error) if allow_missing_leaf && error.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            matched => matched?,
        }
        check_leaf(&path, &rustix::fs::fstat(&self.leaf)?, uid)?;
        match leaf_marker(&self.leaf, &path)? {
            Some((owner, stamp))
                if self.phase != Phase::FinishEmpty
                    && owner == self.agent.to_string()
                    && stamp == self.identity.marker =>
            {
                Ok(true)
            }
            None if self.phase == Phase::FinishEmpty => Ok(true),
            _ => Err(io::Error::other("agent temp leaf claim changed")),
        }
    }

    fn finish_empty(&self, dry_run: bool) -> io::Result<&'static str> {
        debug_assert_eq!(self.phase, Phase::FinishEmpty);
        debug_assert_eq!(self.identity.root.0, self.identity.leaf.0);
        let result = if dry_run {
            ensure_empty(&self.leaf, false).map(|()| "would_remove")
        } else {
            rustix::fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::REMOVEDIR)
                .map(|()| "removed")
                .map_err(io::Error::from)
        };
        result.map_err(|error| match error.kind() {
            io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists => io::Error::new(
                error.kind(),
                format!(
                    "agent temp leaf {} is missing its {MARKER} ownership marker and still contains scratch. Inspect it and move the remaining contents outside the agent temp root before retrying `aether storage gc`",
                    self.root.join(&self.name).display()
                ),
            ),
            _ => error,
        })
    }

    fn finish(&self) -> io::Result<()> {
        debug_assert_eq!(self.phase, Phase::Remove);
        debug_assert!(self.walk.is_finished());
        ensure_empty(&self.leaf, true)?;
        assert!(self.recheck(false)?);
        rustix::fs::unlinkat(&self.leaf, MARKER, AtFlags::empty())?;
        rustix::fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

fn open_checked_root(root: &Path, instance: &str, uid: u32) -> io::Result<OwnedFd> {
    if normalize_root(root)? != root || instance.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid agent temp root or instance",
        ));
    }
    check_ancestors(root, uid)?;
    open_root(root, uid)
}

fn inspect_leaf(
    root_stat: &Stat,
    leaf: &OwnedFd,
    path: &Path,
    agent: AgentId,
    receipt: Option<CleanupIdentity>,
) -> io::Result<Result<(CleanupIdentity, Phase), &'static str>> {
    let leaf_stat = rustix::fs::fstat(leaf)?;
    check_leaf(path, &leaf_stat, rustix::process::geteuid().as_raw())?;
    same_filesystem(root_stat, &leaf_stat)?;
    let dirs = (inode(root_stat), inode(&leaf_stat));
    debug_assert!(receipt.is_none_or(|saved| saved.root == dirs.0));
    if receipt.is_some_and(|saved| saved.leaf != dirs.1) {
        return Ok(Err("directory identity changed"));
    }
    let (marker, phase) = match leaf_marker(leaf, path)? {
        Some((claim, stamp)) if claim == agent.to_string() => (stamp, Phase::Preflight),
        Some(_) => return Ok(Err("different agent owner")),
        None => match receipt {
            Some(saved) => (saved.marker, Phase::FinishEmpty),
            None => return Ok(Err("ownership unproven")),
        },
    };
    let identity = CleanupIdentity {
        root: dirs.0,
        leaf: dirs.1,
        marker,
    };
    if receipt.is_some_and(|saved| saved != identity) {
        return Ok(Err("agent claim changed"));
    }
    Ok(Ok((identity, phase)))
}

type MarkerStamp = (u64, u64, i64, i64);

fn leaf_marker(leaf: &OwnedFd, path: &Path) -> io::Result<Option<(String, MarkerStamp)>> {
    let (claim, stat) = match read_marker_with_metadata(leaf, path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    debug_assert!(stat.is_file());
    debug_assert!(claim.len() <= MAX_MARKER_BYTES as usize);
    Ok(Some((
        claim,
        (stat.dev(), stat.ino(), stat.ctime(), stat.ctime_nsec()),
    )))
}

#[allow(clippy::unnecessary_cast)]
fn inode(stat: &Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

fn same_directory(
    parent: impl AsFd,
    name: impl rustix::path::Arg,
    opened: impl AsFd,
) -> io::Result<()> {
    let named = rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let opened = rustix::fs::fstat(opened)?;
    if file_type(&named) != FileType::Directory || inode(&named) != inode(&opened) {
        return Err(io::Error::other("agent temp directory identity changed"));
    }
    Ok(())
}

fn same_filesystem(parent: &Stat, child: &Stat) -> io::Result<()> {
    debug_assert_eq!(file_type(parent), FileType::Directory);
    debug_assert_eq!(file_type(child), FileType::Directory);
    if child.st_dev != parent.st_dev {
        return Err(io::Error::other(
            "agent temp cleanup refuses a different filesystem",
        ));
    }
    Ok(())
}

fn ensure_empty(leaf: &OwnedFd, allow_marker: bool) -> io::Result<()> {
    for entry in Dir::read_from(leaf)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." && !(allow_marker && name == c".aether-instance") {
            return Err(io::Error::new(
                io::ErrorKind::DirectoryNotEmpty,
                "agent temp leaf still contains entries",
            ));
        }
    }
    Ok(())
}

/// Remove only a leaf Aether created for this exact agent and instance.
/// The caller must reserve admission for the duration of the call.
pub fn collect_leaf(
    root: &Path,
    agent: AgentId,
    instance: &str,
    dry_run: bool,
) -> io::Result<&'static str> {
    let mut cleanup = match LeafCleanup::open(root, agent, instance, None)? {
        CleanupClaim::Owned(cleanup) => cleanup,
        CleanupClaim::Kept(reason) => return Ok(reason),
    };
    loop {
        if let Some(result) = cleanup.batch(dry_run)? {
            return Ok(result);
        }
    }
}
