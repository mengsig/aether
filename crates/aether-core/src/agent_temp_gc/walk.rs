use std::ffi::CString;
use std::io;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, Dir, FileType, Mode};

use super::{DIR_FLAGS, file_type, inode, same_directory, same_filesystem};

const BATCH_STEPS: usize = 256;
const BATCH_TIME: Duration = Duration::from_millis(10);
const MAX_DEPTH: usize = 64;

#[derive(Debug)]
struct Frame {
    name: CString,
    dir: Dir,
}

#[derive(Debug)]
pub(super) struct Walk {
    frames: Vec<Frame>,
}

impl Walk {
    pub(super) fn new(leaf: &OwnedFd) -> io::Result<Self> {
        Ok(Self {
            frames: vec![Frame {
                name: c".".into(),
                dir: Dir::read_from(leaf)?,
            }],
        })
    }

    pub(super) fn is_finished(&self) -> bool {
        self.frames.is_empty()
    }

    pub(super) fn batch(&mut self, remove: bool) -> io::Result<bool> {
        debug_assert!(!self.frames.is_empty());
        debug_assert!(self.frames.len() <= MAX_DEPTH);
        for pair in self.frames.windows(2) {
            same_directory(pair[0].dir.fd()?, &pair[1].name, pair[1].dir.fd()?)?;
        }
        let start = Instant::now();
        for _ in 0..BATCH_STEPS {
            self.step(remove)?;
            if self.frames.is_empty() {
                return Ok(true);
            }
            if start.elapsed() >= BATCH_TIME {
                break;
            }
        }
        Ok(false)
    }

    fn step(&mut self, remove: bool) -> io::Result<()> {
        let depth = self.frames.len();
        debug_assert!((1..=MAX_DEPTH).contains(&depth));
        let frame = &mut self.frames[depth - 1];
        let Some(entry) = frame.dir.next().transpose()? else {
            return self.leave(remove);
        };
        let name = entry.file_name();
        if name == c"." || name == c".." || (depth == 1 && name == c".aether-instance") {
            return Ok(());
        }
        let dir = frame.dir.fd()?;
        let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if file_type(&stat) != FileType::Directory {
            if remove {
                rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
            }
            return Ok(());
        }
        if depth == MAX_DEPTH {
            return Err(io::Error::other(
                "agent temp directory depth exceeds cleanup limit",
            ));
        }
        let child = rustix::fs::openat(dir, name, DIR_FLAGS, Mode::empty())?;
        let child_stat = rustix::fs::fstat(&child)?;
        if inode(&stat) != inode(&child_stat) {
            return Err(io::Error::other("agent temp directory identity changed"));
        }
        same_filesystem(&rustix::fs::fstat(dir)?, &child_stat)?;
        self.frames.push(Frame {
            name: name.into(),
            dir: Dir::new(child)?,
        });
        debug_assert_eq!(self.frames.len(), depth + 1);
        Ok(())
    }

    fn leave(&mut self, remove: bool) -> io::Result<()> {
        let Some(frame) = self.frames.pop() else {
            return Err(io::Error::other(
                "agent temp walk has no directory to leave",
            ));
        };
        debug_assert_eq!(frame.name.as_c_str() == c".", self.frames.is_empty());
        debug_assert!(self.frames.len() < MAX_DEPTH);
        if let Some(parent) = self.frames.last() {
            let dir = parent.dir.fd()?;
            same_directory(dir, &frame.name, frame.dir.fd()?)?;
            if remove {
                rustix::fs::unlinkat(dir, &frame.name, AtFlags::REMOVEDIR)?;
            }
        }
        Ok(())
    }
}
