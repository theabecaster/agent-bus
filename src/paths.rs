use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct BusPaths {
    pub data_dir: PathBuf,
}

impl BusPaths {
    pub fn resolve(override_dir: Option<PathBuf>) -> io::Result<Self> {
        let data_dir = if let Some(dir) = override_dir {
            dir
        } else if let Ok(env_dir) = std::env::var("AGENT_BUS_DIR") {
            if !env_dir.trim().is_empty() {
                PathBuf::from(env_dir)
            } else {
                default_data_dir()?
            }
        } else {
            default_data_dir()?
        };
        Ok(Self { data_dir })
    }

    pub fn ensure_dir(&self) -> io::Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        fs::set_permissions(&self.data_dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    pub fn socket_path(&self) -> PathBuf {
        self.data_dir.join("bus.sock")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("bus.db")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.data_dir.join("broker.lock")
    }

    pub fn pid_path(&self) -> PathBuf {
        self.data_dir.join("broker.pid")
    }

    pub fn log_path(&self) -> PathBuf {
        self.data_dir.join("broker.log")
    }

    pub fn cursors_dir(&self) -> PathBuf {
        self.data_dir.join("cursors")
    }
}

fn default_data_dir() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "HOME environment variable not set")
    })?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("agent-bus")
        .join("data"))
}

pub fn set_private_umask() {
    unsafe {
        libc::umask(0o077);
    }
}

pub fn chmod_0600(path: &Path) -> io::Result<()> {
    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Exclusive non-blocking advisory flock guard held for the lifetime of the broker.
/// Automatically released by the kernel even if the broker crashes or receives SIGKILL.
pub struct FlockGuard {
    _file: File,
}

impl FlockGuard {
    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        chmod_0600(path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Ok(Some(Self { _file: file }))
        } else {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                Ok(None)
            } else {
                Err(err)
            }
        }
    }
}
