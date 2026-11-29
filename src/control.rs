use crate::command::{Command, Status};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, RwLock,
    },
    thread,
    time::{Duration, Instant},
};
use xr_app_sdk::control::{read_reply, read_request, write_message, Protocol, Reply, Request};

const TIMEOUT: Duration = Duration::from_secs(5);

pub fn default_socket() -> PathBuf {
    let uid = unsafe { libc::geteuid() };
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|p| p.join("xr-cinema"))
        .unwrap_or_else(|| std::env::temp_dir().join(format!("xr-cinema-{uid}")));
    dir.join("control.sock")
}

pub struct Pending {
    pub command: Command,
    pub expires: Instant,
    pub reply: mpsc::Sender<Result<Value, String>>,
}

fn serve(
    stream: &mut UnixStream,
    queue: &mpsc::SyncSender<Pending>,
    latest: &RwLock<Status>,
) -> Result<()> {
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut id = Value::Null;
    let result: Result<Value> = (|| {
        let request: Request<Command> = read_request(&mut *stream)?;
        id = request.id;
        {
            let state = latest
                .read()
                .map_err(|_| anyhow::anyhow!("player offline"))?;
            if matches!(request.command, Command::Status) {
                return Ok(serde_json::to_value(&*state)?);
            }
            ensure!(state.ready, "player is starting; wait for ready");
        }
        if let Command::Open { path } = &request.command {
            ensure!(path.is_absolute(), "open requires an absolute local path");
        }
        let (reply, result) = mpsc::channel();
        queue
            .try_send(Pending {
                command: request.command,
                expires: Instant::now() + TIMEOUT,
                reply,
            })
            .context("player busy or offline")?;
        result.recv_timeout(TIMEOUT)?.map_err(anyhow::Error::msg)
    })();
    let response = match result {
        Ok(state) => Reply {
            protocol: Protocol::V1,
            id,
            ok: true,
            state: Some(state),
            error: None,
        },
        Err(err) => Reply {
            protocol: Protocol::V1,
            id,
            ok: false,
            state: None,
            error: Some(err.to_string()),
        },
    };
    write_message(stream, &response)
}

pub struct Server {
    pub requests: mpsc::Receiver<Pending>,
    path: PathBuf,
    _lock: File,
    stopping: Arc<AtomicBool>,
    listener: Option<thread::JoinHandle<()>>,
    latest: Arc<RwLock<Status>>,
}

impl Server {
    pub fn start(path: &Path) -> Result<Self> {
        let parent = path.parent().context("socket directory missing")?;
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
            _ => (),
        }
        let meta = fs::symlink_metadata(parent)?;
        ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "control socket needs a private, user-owned directory"
        );
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.with_extension("lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        match fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_socket() => fs::remove_file(path)?,
            Ok(_) => bail!("unexpected file at {}", path.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let (queue, requests) = mpsc::sync_channel(16);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let latest = Arc::new(RwLock::new(Status::initial()));
        let snapshot = latest.clone();
        let worker = thread::spawn(move || {
            let clients = Arc::new(AtomicUsize::new(0));
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                if stop.load(Ordering::Acquire) {
                    break;
                }
                if clients.load(Ordering::Relaxed) >= 8 {
                    continue;
                }
                clients.fetch_add(1, Ordering::Relaxed);
                let clients = clients.clone();
                let queue = queue.clone();
                let snapshot = snapshot.clone();
                thread::spawn(move || {
                    if let Err(error) = serve(&mut stream, &queue, &snapshot) {
                        eprintln!("xr-app-control.v1 connection: {error:#}");
                    }
                    clients.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        Ok(Self {
            requests,
            path: path.into(),
            _lock: lock,
            stopping,
            listener: Some(worker),
            latest,
        })
    }

    pub fn publish(&self, state: &Status) {
        self.latest
            .write()
            .expect("status snapshot")
            .clone_from(state);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if UnixStream::connect(&self.path).is_ok() {
            if let Some(worker) = self.listener.take() {
                if worker.join().is_err() {
                    eprintln!("xr-app-control.v1 listener panicked during shutdown");
                }
            }
        }
        match fs::remove_file(&self.path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => eprintln!("removing xr-app-control.v1 socket during shutdown: {error}"),
        }
    }
}

pub fn send(path: &Path, command: Command) -> Result<Value> {
    let mut stream =
        UnixStream::connect(path).with_context(|| format!("connecting to {}", path.display()))?;
    stream.set_read_timeout(Some(TIMEOUT + Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    write_message(
        &mut stream,
        &Request {
            protocol: Protocol::V1,
            id: Value::from(1),
            command,
        },
    )?;
    let response: Reply<Value> = read_reply(&mut stream)?;
    ensure!(
        response.id == Value::from(1),
        "xr-app-control.v1 reply id does not match request"
    );
    if let Some(error) = response.error {
        bail!("{error}");
    }
    serde_json::to_value(response).context("encoding xr-app-control.v1 reply")
}
