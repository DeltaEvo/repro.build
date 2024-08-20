use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use fuser::{
    ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request,
};
use libc::{ENOENT, ENOSYS};
use nix::{fcntl, unistd};

mod control;
mod inode;

const NAME: &'static str = env!("CARGO_PKG_NAME");
const TTL: Duration = Duration::from_secs(1);

struct Rule {
    tool: String,
    input: String,
    output: String,
}

impl Rule {
    fn is_inside(&self, table: &inode::Table, parent: inode::Inode) -> bool {
        struct OsStrEq<'a>(&'a str);

        impl<'a> PartialEq<std::rc::Rc<OsStr>> for OsStrEq<'a> {
            fn eq(&self, other: &std::rc::Rc<OsStr>) -> bool {
                *self.0 == **other
            }
        }

        if parent.is_root() {
            return !self.output.contains('/')
        }

        let name = table.name(parent);
        let parents = table.parents(parent);

        let expected = std::iter::once(name).chain(parents);

        self.output
            .split('/')
            .rev()
            .skip(1)
            .map(OsStrEq)
            .eq(expected)
    }

    fn filename(&self) -> &str {
        if let Some((parent, file)) = self.output.rsplit_once('/') {
            file
        } else {
            &self.output
        }
    }
}

#[derive(Default)]
struct Filesystem {
    root: RawFd,
    inodes: inode::Table,
    tools: Vec<String>,
    rules: Vec<Rule>,
}

impl Filesystem {
    fn new(mountpoint: &Path) -> Self {
        let root = fcntl::open(
            mountpoint,
            fcntl::OFlag::O_RDONLY | fcntl::OFlag::O_DIRECTORY | fcntl::OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )
        .unwrap();
        Filesystem {
            root,
            inodes: Default::default(),
            tools: vec![],
            rules: vec![],
        }
    }
}

fn nix_filetype_to_fuse_filetype(kind: nix::dir::Type) -> fuser::FileType {
    match kind {
        nix::dir::Type::Fifo => fuser::FileType::NamedPipe,
        nix::dir::Type::CharacterDevice => fuser::FileType::CharDevice,
        nix::dir::Type::Directory => fuser::FileType::Directory,
        nix::dir::Type::BlockDevice => fuser::FileType::BlockDevice,
        nix::dir::Type::File => fuser::FileType::RegularFile,
        nix::dir::Type::Symlink => fuser::FileType::Symlink,
        nix::dir::Type::Socket => fuser::FileType::Socket,
    }
}

fn open_inode(
    root: RawFd,
    flags: fcntl::OFlag,
    inodes: &inode::Table,
    inode: inode::Inode,
) -> nix::Result<RawFd> {
    if inode.is_root() {
        return Ok(root);
    }

    let parent = inodes.parent(inode);
    let name = inodes.name(inode);
    let parent_fd = open_inode(root, fcntl::OFlag::O_PATH, inodes, parent)?;

    let fd = fcntl::openat(
        Some(parent_fd),
        &*name,
        flags,
        nix::sys::stat::Mode::empty(),
    )?;

    if parent_fd != root {
        unistd::close(parent_fd)?;
    }

    Ok(fd)
}

impl fuser::Filesystem for Filesystem {
    fn lookup(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let ino = self.inodes.lookup(inode::Inode(parent), name);

        if control::is_inside(&self.inodes, ino) {
            reply.entry(
                &TTL,
                &fuser::FileAttr {
                    ino: ino.0,
                    size: 0,
                    blocks: 0,
                    atime: UNIX_EPOCH,
                    mtime: UNIX_EPOCH,
                    ctime: UNIX_EPOCH,
                    crtime: UNIX_EPOCH,
                    kind: control::file_type(&self.inodes, ino).unwrap(),
                    perm: 0o755,
                    nlink: 1,
                    uid: req.uid(),
                    gid: req.gid(),
                    rdev: 0,
                    flags: 0,
                    blksize: 0,
                },
                self.inodes.generation(ino),
            );
        } else {
            let fd = match open_inode(self.root, fcntl::OFlag::O_RDONLY, &self.inodes, ino) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return reply.error(ENOENT),
                Err(e) => {
                    panic!("{:?}", e)
                }
            };

            let stat = nix::sys::stat::fstat(fd).unwrap();

            let sflags = nix::sys::stat::SFlag::from_bits_truncate(stat.st_mode);

            let kind = if sflags.contains(nix::sys::stat::SFlag::S_IFDIR) {
                fuser::FileType::Directory
            } else {
                fuser::FileType::RegularFile
            };

            reply.entry(
                &TTL,
                &fuser::FileAttr {
                    ino: ino.0,
                    size: stat.st_size as u64,
                    blocks: stat.st_blocks as u64,
                    atime: UNIX_EPOCH + Duration::from_secs(stat.st_atime as u64),
                    mtime: UNIX_EPOCH + Duration::from_secs(stat.st_mtime as u64),
                    ctime: UNIX_EPOCH + Duration::from_secs(stat.st_ctime as u64),
                    crtime: UNIX_EPOCH + Duration::from_secs(stat.st_ctime as u64), // TODO: crtime
                    kind,
                    perm: stat.st_mode as u16,
                    nlink: stat.st_nlink,
                    uid: stat.st_uid,
                    gid: stat.st_gid,
                    rdev: stat.st_rdev as u32,
                    flags: 0,
                    blksize: stat.st_blksize as u32,
                },
                self.inodes.generation(ino),
            );
            //reply.error(ENOENT);
        }
    }

    fn opendir(&mut self, _req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        let ino = inode::Inode(ino);

        if control::is_inside(&self.inodes, ino) {
            reply.opened(0, 0);
        } else {
            let fd = open_inode(self.root, fcntl::OFlag::O_RDONLY, &self.inodes, ino).unwrap();
            reply.opened(fd as u64, 0);
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let ino = inode::Inode(ino);
        let parent_ino = if ino.is_root() {
            inode::Inode(0)
        } else {
            self.inodes.parent(ino)
        };

        let mut offset: u64 = offset.try_into().unwrap();

        if control::is_inside(&self.inodes, ino) {
            let reply = move |entries: Result<
                &mut dyn Iterator<Item = (Cow<'static, OsStr>, fuser::FileType)>,
                i32,
            >|
                  -> Option<(ReplyDirectory, u64, usize)> {
                let entries = match entries {
                    Ok(entries) => entries,
                    Err(err) => {
                        reply.error(err);
                        return None;
                    }
                };
                let entries = entries.map(|(name, file_type)| (name, 0, file_type));

                let extra = [
                    (".", ino.0, fuser::FileType::Directory),
                    ("..", parent_ino.0, fuser::FileType::Directory),
                ]
                .map(|(name, ino, file_type)| (OsStr::new(name).into(), ino, file_type))
                .into_iter();

                let mut saved_index = 0;

                for (index, entry) in extra.chain(entries).enumerate() {
                    if offset == 0 {
                        let (name, inode, file_type) = entry;

                        // i + 1 means the index of the next entry
                        let end = reply.add(inode, index as i64 + 1, file_type, name);

                        if end {
                            reply.ok();
                            return None;
                        }
                    }
                    offset = offset.saturating_sub(1);
                    saved_index = index;
                }

                Some((reply, offset, saved_index))
            };
            let mut entries = control::readdir(&self.inodes, ino)
                .expect("file is not a directory")
                .iter()
                .map(|file| {
                    (
                        OsStr::new(*file).into(),
                        control::file_type(&self.inodes, ino).unwrap(),
                    )
                });

            if let Some((reply, _, _)) = reply(Ok(&mut entries)) {
                reply.ok();
            }
        } else {
            let mut entries = if ino.is_root() {
                vec![
                    (control::ROOT_DIRECTORY, fuser::FileType::Directory),
                    // ("hello", fuser::FileType::RegularFile),
                ]
            } else {
                vec![]
            };

            entries.extend(self.rules.iter()
                .filter(|rule| rule.is_inside(&self.inodes, ino))
                .map(|rule| {
                    (&*rule.filename().to_owned().leak(), fuser::FileType::RegularFile)
                })
            );

            let fd: i32 = fh.try_into().unwrap();

            assert!(fd != 0);

            let offset = offset as usize;
            let static_offset = std::cmp::min(offset, entries.len());
            let dir_offset = offset - static_offset;

            unistd::lseek(fd, dir_offset.try_into().unwrap(), unistd::Whence::SeekSet).unwrap();

            let mut dir = nix::dir::Dir::from_fd(fd).unwrap();

            enum File {
                Real(nix::Result<nix::dir::Entry>),
                Virtual((&'static str, fuser::FileType)),
            }

            let files = entries
                .iter()
                .copied()
                .map(File::Virtual)
                .chain(dir.iter().map(File::Real));

            for (index, entry) in files.enumerate().skip(static_offset) {
                let end = match entry {
                    File::Real(Ok(entry)) => {
                        let name = OsStr::from_bytes(entry.file_name().to_bytes());
                        let file_type = nix_filetype_to_fuse_filetype(entry.file_type().unwrap());

                        reply.add(0, index as i64 + 1, file_type, name)
                    }
                    File::Real(Err(e)) => return reply.error(e as i32),
                    File::Virtual((name, file_type)) => {
                        reply.add(0, index as i64 + 1, file_type, name)
                    }
                };
                if end {
                    break;
                }
            }
            std::mem::forget(dir);
            reply.ok();
        };
    }

    fn open(&mut self, _req: &Request<'_>, _ino: u64, _flags: i32, reply: ReplyOpen) {
        // TODO: only use direct io for virtual files
        reply.opened(0, fuser::consts::FOPEN_DIRECT_IO);
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let ino = inode::Inode(ino);

        if control::is_inside(&self.inodes, ino) {
            let data = control::read(&self.inodes, ino).unwrap();

            let start = offset as usize;
            let end = offset as usize + size as usize;

            if start > data.len() {
                reply.data(&[]);
            } else if end > data.len() {
                reply.data(&data[start..]);
            } else {
                reply.data(&data[start..end]);
            }
        } else {
            reply.error(ENOSYS);
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        write_flags: u32,
        flags: i32,
        lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let ino = inode::Inode(ino);

        if control::is_inside(&self.inodes, ino) {
            control::write(
                &self.inodes,
                ino,
                offset,
                data,
                &mut self.tools,
                &mut self.rules,
            );
            reply.written(data.len() as u32)
        } else {
            reply.error(ENOSYS);
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let parent = inode::Inode(parent);

        if control::is_inside(&self.inodes, parent) {
            control::unlink(&self.inodes, parent, name, reply);
        } else {
            reply.error(ENOSYS);
        }
    }

    fn getattr(&mut self, req: &Request<'_>, ino: u64, reply: ReplyAttr) {
        let ino = inode::Inode(ino);

        let kind = if ino.is_root() {
            fuser::FileType::Directory
        } else {
            control::file_type(&self.inodes, ino).unwrap()
        };

        reply.attr(
            &TTL,
            &fuser::FileAttr {
                ino: ino.0,
                size: 0,
                blocks: 0,

                atime: UNIX_EPOCH,
                mtime: UNIX_EPOCH,
                ctime: UNIX_EPOCH,
                crtime: UNIX_EPOCH,
                kind,
                perm: 0o755,
                nlink: 1,
                uid: req.uid(),
                gid: req.gid(),
                rdev: 0,
                flags: 0,
                blksize: 0,
            },
        );
    }
}

pub fn mount(mountpoint: &Path) -> io::Result<()> {
    fuser::mount2(
        Filesystem::new(mountpoint),
        mountpoint,
        &[
            fuser::MountOption::RW,
            fuser::MountOption::FSName(NAME.to_string()),
            fuser::MountOption::AllowOther,
            fuser::MountOption::AutoUnmount,
        ],
    )
}

#[derive(Debug)]
pub struct Remote {
    dir: PathBuf,
}

pub fn remote(mountpoint: &Path) -> Option<Remote> {
    let control_directory = mountpoint.join(control::ROOT_DIRECTORY);

    if control_directory.exists() {
        Some(Remote {
            dir: control_directory,
        })
    } else {
        None
    }
}

impl Remote {
    pub fn pid(&self) -> io::Result<u32> {
        let pid = fs::read(self.dir.join("pid"))?;
        let pid = String::from_utf8(pid).expect("pid is not utf8");
        let pid = pid.parse().expect("pid is not a number");
        Ok(pid)
    }

    pub fn unmount(self) -> io::Result<()> {
        fs::remove_file(self.dir.join("pid"))
    }
}
