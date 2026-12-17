use std::{
    env,
    ffi::OsStr,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    os::unix::{
        io::{AsRawFd, RawFd},
        net::UnixStream,
        process::CommandExt,
    },
    process::{Child, Command},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use tracing::{error, info, trace};
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::{Client, DisplayHandle};

use crate::{utils::user_data::UserDataMap, wayland::compositor::CompositorClientState};

#[cfg(test)]
use super::x11_sockets::prepare_x11_sockets_in;
use super::x11_sockets::{X11Lock, prepare_x11_sockets};

/// An X11 display reservation that outlives individual Xwayland processes.
///
/// It keeps the X11 lock file and listening sockets alive while no server is
/// running, so connections can be queued and Xwayland can later start on the
/// same display. Clones share the reservation; the lock and sockets are removed
/// when the last clone is dropped.
///
/// Use [`spawn`](Self::spawn) or
/// [`spawn_with_inherited_env`](Self::spawn_with_inherited_env) to start
/// Xwayland on the reservation.
#[derive(Debug, Clone)]
pub struct XWaylandDisplay(Arc<ReservedDisplay>);

#[derive(Debug)]
struct ReservedDisplay {
    sockets: Vec<UnixStream>,
    lock: X11Lock,
    in_use: AtomicBool,
}

#[derive(Debug)]
struct ReservationClaim {
    display: XWaylandDisplay,
}

impl Drop for ReservationClaim {
    fn drop(&mut self) {
        self.display.release();
    }
}

impl XWaylandDisplay {
    /// Reserve a display number and its listening sockets without starting Xwayland.
    ///
    /// `display` selects a specific display number; passing `None` picks the
    /// first free display. The reservation is released when the last clone is
    /// dropped.
    pub fn new(display: Option<u32>, open_abstract_socket: bool) -> std::io::Result<Self> {
        let (lock, sockets) = prepare_x11_sockets(display, open_abstract_socket)?;
        Ok(Self::from_parts(lock, sockets))
    }

    #[cfg(test)]
    fn new_in(
        base_dir: &std::path::Path,
        display: Option<u32>,
        open_abstract_socket: bool,
    ) -> std::io::Result<Self> {
        let (lock, sockets) = prepare_x11_sockets_in(base_dir, display, open_abstract_socket)?;
        Ok(Self::from_parts(lock, sockets))
    }

    fn from_parts(lock: X11Lock, sockets: Vec<UnixStream>) -> Self {
        Self(Arc::new(ReservedDisplay {
            sockets,
            lock,
            in_use: AtomicBool::new(false),
        }))
    }

    /// The reserved X11 display number.
    pub fn display_number(&self) -> u32 {
        self.0.lock.display_number()
    }

    /// Listening sockets to watch for pending connections. Do not accept them;
    /// Xwayland must accept the queued connections after it starts.
    ///
    /// Use [`UnixStream::try_clone`] to register a copy with an event loop.
    pub fn listen_sockets(&self) -> &[UnixStream] {
        &self.0.sockets
    }

    /// Starts Xwayland on this display reservation. `Xwayland` starts with only
    /// `PATH` and `XDG_RUNTIME_DIR` from the compositor's environment; use
    /// [`spawn_with_inherited_env`](Self::spawn_with_inherited_env) to inherit
    /// the whole environment.
    ///
    /// Keep this reservation to watch for connections before startup and to
    /// restart the server without changing `DISPLAY`. Stop watching the
    /// listening sockets before starting the server and leave pending
    /// connections for Xwayland to accept. Starting a second server on the same
    /// reservation fails with [`std::io::ErrorKind::AddrInUse`] until the
    /// previous [`XWayland`] handle is dropped.
    ///
    /// Other arguments and the return value match [`XWayland::spawn`].
    ///
    /// # Errors
    /// Returns an error if the reservation is already in use, or if process
    /// creation or Wayland client insertion fails.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn<K, V, I, A, AI, F>(
        &self,
        dh: &DisplayHandle,
        envs: I,
        extra_args: AI,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
    ) -> std::io::Result<(XWayland, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        XWayland::spawn_inner_on_display(
            dh,
            self.clone(),
            envs,
            extra_args,
            stdout,
            stderr,
            user_data,
            true,
        )
    }

    /// Starts Xwayland on this display reservation, inheriting the compositor's
    /// whole environment. `WAYLAND_SOCKET` is replaced and `envs` is applied
    /// last.
    ///
    /// Keep this reservation to watch for connections before startup and to
    /// restart the server without changing `DISPLAY`. Stop watching the
    /// listening sockets before starting the server and leave pending
    /// connections for Xwayland to accept. Starting a second server on the same
    /// reservation fails with [`std::io::ErrorKind::AddrInUse`] until the
    /// previous [`XWayland`] handle is dropped.
    ///
    /// Other arguments and the return value match
    /// [`XWayland::spawn_with_inherited_env`].
    ///
    /// # Errors
    /// Returns an error if the reservation is already in use, or if process
    /// creation or Wayland client insertion fails.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_inherited_env<K, V, I, A, AI, F>(
        &self,
        dh: &DisplayHandle,
        envs: I,
        extra_args: AI,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
    ) -> std::io::Result<(XWayland, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        XWayland::spawn_inner_on_display(
            dh,
            self.clone(),
            envs,
            extra_args,
            stdout,
            stderr,
            user_data,
            false,
        )
    }

    fn claim(&self) -> std::io::Result<ReservationClaim> {
        self.0
            .in_use
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ReservationClaim {
                display: self.clone(),
            })
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "Xwayland is already running on this display reservation",
                )
            })
    }

    fn release(&self) {
        self.0.in_use.store(false, Ordering::Release);
    }
}

/// A handle to a running XWayland process. Using XWayland as an xserver for
/// X11-based clients requires two connections: one wayland socket, where
/// XWayland creates surfaces for its clients, and one X11 socket, where a
/// compositor's implementation of an X11 window manager connects and handles
/// X11 events.
///
/// ```text
///            ┌───────────────────┐
///            │                   │
///            │                   │ X11 Clients
///            │     Xwayland      │ ◄─────
///            │                   │
///            │                   │
///            └──┬──────────────▲─┘
///               │              │
/// Wayland Socket│              │ X11 Socket
///               │              │
///               │              │
///  ┌────────────▼──────────────┼────────────┐
///  │  Compositor               │            │
///  │                         ┌─┴───────┐    │
///  │                         │ XWM     │    │
///  │                         │         │    │
///  │                         └─────────┘    │
///  │                                        │
///  └────────────────────────────────────────┘
/// ```
///
/// This struct handles integrating the XWayland process itself into the event
/// loop, but a [separate X11 window manager implementation](crate::xwayland::xwm::X11Wm)
/// is needed as well to support X11 clients.
///
/// To shut down the instance, dropping this handle is generally sufficient,
/// along with the X11 connection that was passed to the window manager
/// implementation, if any. The process will die once the connections to it
/// are closed.
#[derive(Debug)]
pub struct XWayland {
    inner: Arc<Mutex<Instance>>,
    source: calloop::generic::Generic<calloop::generic::FdWrapper<RawFd>>,

    // So we can disconnect the client on drop.
    dh: DisplayHandle,
    client: Client,
}

/// Events generated by an [XWayland] instance.
#[derive(Debug)]
pub enum XWaylandEvent {
    /// The XWayland server is ready
    Ready {
        /// A privileged X11 connection to XWayland.
        x11_socket: UnixStream,

        /// The display number the XWayland server is using.
        ///
        /// This can be useful to set the `DISPLAY` variable manually when
        /// spawning processes that may use XWayland.
        display_number: u32,
    },

    /// The XWayland server exited unexpectedly during startup.
    Error,
}

impl XWayland {
    /// Spawns an XWayland server instance. `Xwayland` must be on the `PATH` and
    /// executable.
    ///
    /// `Xwayland` starts with only `PATH` and `XDG_RUNTIME_DIR` from the
    /// compositor's environment, plus `envs`. To pass the whole environment
    /// instead, use [`spawn_with_inherited_env`](Self::spawn_with_inherited_env).
    ///
    /// To start Xwayland on demand and keep its display reserved across
    /// restarts, reserve a [`XWaylandDisplay`] and use
    /// [`XWaylandDisplay::spawn`].
    ///
    /// ## Arguments
    ///
    /// - `display` - if provided, only the given display number will be tested.
    ///   If you wish smithay to choose a display for you, pass `None`.
    /// - `envs` - Allows additionally environment variables to be set when
    ///   launching XWayland.
    /// - `extra_args` - Additional command-line arguments to pass to Xwayland
    ///   (e.g. `-enable-ei-portal`).
    /// - `open_abstract_socket` - Open an abstract socket as well as filesystem
    ///   sockets (only on available on Linux).
    /// - `stdout, stderr` - Allows redirecting stdout and stderr of the
    ///   XWayland process. XWayland output is rarely useful, so `Stdio::null()`
    ///   is a good choice if you're not sure.
    /// - `user_data` - Allows mutating the `XWaylandClientData::user_data`-map
    ///   before the client is added to the wayland display. Useful for
    ///   initializing state for global filters.
    ///
    /// Returns a handle to the XWayland instance and the
    /// [Client](wayland_server::Client) representing the XWayland server. The
    /// handle can be inserted in your event loop, and If everything goes well,
    /// you'll eventually receive an `XWaylandEvent::Ready`, indicating that
    /// it's time to start the X11 window manager.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn<K, V, I, A, AI, F>(
        dh: &DisplayHandle,
        display: impl Into<Option<u32>>,
        envs: I,
        extra_args: AI,
        open_abstract_socket: bool,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
    ) -> std::io::Result<(Self, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        Self::spawn_inner(
            dh,
            display,
            envs,
            extra_args,
            open_abstract_socket,
            stdout,
            stderr,
            user_data,
            true,
        )
    }

    /// Spawns an `Xwayland` server instance that inherits the compositor's
    /// whole environment. `Xwayland` must be on the `PATH` and executable.
    /// Use it when `Xwayland` needs variables that [`spawn`](Self::spawn) drops.
    ///
    /// `WAYLAND_SOCKET` is always replaced, and `envs` is applied last, so it
    /// can override inherited variables. The arguments and return value are
    /// the same as for [`spawn`](Self::spawn).
    ///
    /// # Errors
    ///
    /// Returns an error if the X11 sockets cannot be set up, `Xwayland` cannot
    /// be started, or its client cannot be added to the display.
    ///
    /// To start Xwayland on demand and keep its display reserved across
    /// restarts, reserve a [`XWaylandDisplay`] and use
    /// [`XWaylandDisplay::spawn_with_inherited_env`].
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_inherited_env<K, V, I, A, AI, F>(
        dh: &DisplayHandle,
        display: impl Into<Option<u32>>,
        envs: I,
        extra_args: AI,
        open_abstract_socket: bool,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
    ) -> std::io::Result<(Self, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        Self::spawn_inner(
            dh,
            display,
            envs,
            extra_args,
            open_abstract_socket,
            stdout,
            stderr,
            user_data,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_inner<K, V, I, A, AI, F>(
        dh: &DisplayHandle,
        display: impl Into<Option<u32>>,
        envs: I,
        extra_args: AI,
        open_abstract_socket: bool,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
        clear_env: bool,
    ) -> std::io::Result<(Self, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        let reservation = XWaylandDisplay::new(display.into(), open_abstract_socket)?;
        Self::spawn_inner_on_display(
            dh,
            reservation,
            envs,
            extra_args,
            stdout,
            stderr,
            user_data,
            clear_env,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_inner_on_display<K, V, I, A, AI, F>(
        dh: &DisplayHandle,
        reservation: XWaylandDisplay,
        envs: I,
        extra_args: AI,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
        clear_env: bool,
    ) -> std::io::Result<(Self, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        let claim = reservation.claim()?;
        Self::spawn_on_claimed_display(
            dh,
            &reservation,
            claim,
            envs,
            extra_args,
            stdout,
            stderr,
            user_data,
            clear_env,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_on_claimed_display<K, V, I, A, AI, F>(
        dh: &DisplayHandle,
        reservation: &XWaylandDisplay,
        claim: ReservationClaim,
        envs: I,
        extra_args: AI,
        stdout: impl Into<std::process::Stdio>,
        stderr: impl Into<std::process::Stdio>,
        user_data: F,
        clear_env: bool,
    ) -> std::io::Result<(Self, Client)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
        AI: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
        F: FnOnce(&UserDataMap),
    {
        let (x_wm_x11, x_wm_me) = UnixStream::pair()?;
        let (wl_x11, wl_me) = UnixStream::pair()?;
        let display_number = reservation.display_number();
        let listen_sockets = reservation.listen_sockets();

        // XWayland writes the the display number and a newline to this pipe when it's ready.
        let (displayfd_recv, displayfd_send) =
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::NONBLOCK | rustix::pipe::PipeFlags::CLOEXEC)?;

        let mut command = Command::new("Xwayland");

        command
            .stdout(stdout)
            .stderr(stderr)
            .arg(format!(":{display_number}"))
            .arg("-verbose")
            .arg("-rootless")
            .arg("-terminate")
            .arg("-wm")
            .arg(x_wm_x11.as_raw_fd().to_string())
            .arg("-displayfd")
            .arg(displayfd_send.as_raw_fd().to_string());

        for socket in listen_sockets {
            command.arg("-listenfd").arg(socket.as_raw_fd().to_string());
        }

        for arg in extra_args {
            command.arg(arg);
        }

        if clear_env {
            // Setup the environment; clear everything except PATH and XDG_RUNTIME_DIR.
            command.env_clear();
            for (key, value) in env::vars_os() {
                if key.to_str() == Some("PATH") || key.to_str() == Some("XDG_RUNTIME_DIR") {
                    command.env(key, value);
                }
            }
        }

        command.env("WAYLAND_SOCKET", format!("{}", wl_x11.as_raw_fd()));
        command.envs(envs);

        unsafe {
            let wayland_socket_fd = wl_x11.as_raw_fd();
            let wm_socket_fd = x_wm_x11.as_raw_fd();
            let pipe_fd = displayfd_send.as_raw_fd();
            let socket_fds: Vec<_> = listen_sockets.iter().map(|socket| socket.as_raw_fd()).collect();

            command.pre_exec(move || {
                // unset the CLOEXEC flag from the sockets we need to pass
                // to xwayland.
                unset_cloexec(wayland_socket_fd)?;
                unset_cloexec(wm_socket_fd)?;
                unset_cloexec(pipe_fd)?;
                for &socket in socket_fds.iter() {
                    unset_cloexec(socket)?;
                }

                Ok(())
            });
        }

        info!("spawning XWayland instance");

        let child = command.spawn()?;

        #[cfg(target_os = "linux")]
        let pidfd = rustix::process::pidfd_open(
            rustix::process::Pid::from_child(&child),
            rustix::process::PidfdFlags::empty(),
        )
        .map_err(|err| tracing::warn!(?err, "Failed to open a pidfd for Xwayland"))
        .ok();
        #[cfg(not(target_os = "linux"))]
        let pidfd = None;

        // SAFETY: RawFd's AsRawFd impl is infallible.
        let wrapper = unsafe { calloop::generic::FdWrapper::new(displayfd_recv.as_raw_fd()) };
        let source = calloop::generic::Generic::new(wrapper, calloop::Interest::READ, calloop::Mode::Level);
        let inner = Instance {
            claim,
            display_fd: displayfd_recv,
            x11_socket: Some(x_wm_me),
        };

        let data_map = UserDataMap::new();
        user_data(&data_map);

        // Insert the client into the display handle. The order is important
        // here; XWayland never starts up at all unless it can roundtrip with
        // wayland.
        let inner = Arc::new(Mutex::new(inner));
        let mut dh = dh.clone();
        let client = dh.insert_client(
            wl_me,
            Arc::new(XWaylandClientData {
                #[cfg(feature = "wayland_frontend")]
                compositor_state: CompositorClientState::default(),
                data_map,
                child: Mutex::new(Some(child)),
                pidfd,
            }),
        )?;

        Ok((
            Self {
                inner,
                source,
                dh,
                client: client.clone(),
            },
            client,
        ))
    }

    /// A file descriptor that becomes readable when the Xwayland process exits.
    ///
    /// This is `None` if the pidfd could not be opened when the server was
    /// started, or if the client has already disconnected.
    pub fn pidfd(&self) -> Option<BorrowedFd<'_>> {
        self.client.get_data::<XWaylandClientData>()?.pidfd()
    }

    /// Returns the X11 display used by the instance, suitable for setting the
    /// `DISPLAY` environment variable.
    pub fn display_number(&self) -> u32 {
        self.inner.lock().unwrap().reservation().display_number()
    }

    /// Returns a file descriptor which can be polled for readiness. When the fd
    /// is readable, the XWayland server's readiness can be checked with
    /// [take_socket](Self::take_socket).
    pub fn poll_fd(&self) -> BorrowedFd<'_> {
        let guard = self.inner.lock().unwrap();

        // SAFETY: we never mutate display_fd, and it lives as long as the instance.
        unsafe { BorrowedFd::borrow_raw(guard.display_fd.as_raw_fd()) }
    }

    /// Checks if the XWayland instance is ready. If XWayland has fully started,
    /// this will return the X11 socket connected to the running instance.
    ///
    /// Calling `take_socket` successfully transfers ownership of the connection
    /// to the caller. After returning `Some` the first time, it will always
    /// return `None`.
    ///
    /// An `Err` result is only returned if the XWayland instance has exited
    /// unexpectedly.
    ///
    /// This is a low-level method. Using the instance as an event source is the
    /// recommended way to interact with it.
    pub fn take_socket(&mut self) -> std::io::Result<Option<UnixStream>> {
        self.inner.lock().unwrap().take_socket()
    }
}

#[derive(Debug)]
struct Instance {
    claim: ReservationClaim,
    x11_socket: Option<UnixStream>,
    display_fd: OwnedFd,
}

impl calloop::EventSource for XWayland {
    type Event = XWaylandEvent;
    type Metadata = ();
    type Ret = ();
    type Error = std::io::Error;

    #[profiling::function]
    fn process_events<F>(
        &mut self,
        readiness: calloop::Readiness,
        token: calloop::Token,
        mut callback: F,
    ) -> std::io::Result<calloop::PostAction>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let mut guard = self.inner.lock().unwrap();

        self.source.process_events(readiness, token, |_, _| {
            let x11_socket = match guard.take_socket() {
                Ok(Some(sockets)) => sockets,
                Ok(None) => return Ok(calloop::PostAction::Continue),
                Err(_) => {
                    callback(XWaylandEvent::Error, &mut ());
                    return Ok(calloop::PostAction::Disable);
                }
            };

            callback(
                XWaylandEvent::Ready {
                    x11_socket,
                    display_number: guard.reservation().display_number(),
                },
                &mut (),
            );

            Ok(calloop::PostAction::Disable)
        })
    }

    fn register(
        &mut self,
        poll: &mut calloop::Poll,
        factory: &mut calloop::TokenFactory,
    ) -> calloop::Result<()> {
        self.source.register(poll, factory)
    }

    fn reregister(
        &mut self,
        poll: &mut calloop::Poll,
        factory: &mut calloop::TokenFactory,
    ) -> calloop::Result<()> {
        self.source.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut calloop::Poll) -> calloop::Result<()> {
        self.source.unregister(poll)
    }
}

impl Drop for XWayland {
    fn drop(&mut self) {
        self.dh
            .backend_handle()
            .kill_client(self.client.id(), DisconnectReason::ConnectionClosed);
    }
}

impl Instance {
    fn reservation(&self) -> &XWaylandDisplay {
        &self.claim.display
    }

    fn take_socket(&mut self) -> std::io::Result<Option<UnixStream>> {
        trace!("checking for XWayland readiness");

        if self.x11_socket.is_none() {
            return Ok(None);
        }

        let mut buf = [0; 64];
        loop {
            let res = rustix::io::read(&self.display_fd, &mut buf);
            trace!(?res, "read from XWayland displayfd");

            match res {
                Ok(0) => return Ok(None),
                Ok(len) if (buf[..len]).contains(&b'\n') => return Ok(self.x11_socket.take()),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) => return Err(err.into()),
                _ => continue,
            }
        }
    }
}

/// Inner `ClientData`-type of an xwayland client.
#[derive(Debug)]
pub struct XWaylandClientData {
    /// client state of the [`crate::wayland::compositor`] module
    #[cfg(feature = "wayland_frontend")]
    pub compositor_state: CompositorClientState,
    data_map: UserDataMap,
    child: Mutex<Option<Child>>,
    pidfd: Option<OwnedFd>,
}

impl ClientData for XWaylandClientData {
    fn disconnected(&self, _client_id: ClientId, reason: DisconnectReason) {
        if let DisconnectReason::ProtocolError(err) = reason {
            error!("Xwayland disconnected: {}", err);
        }

        let mut child = self.child.lock().unwrap().take().unwrap();
        thread::spawn(move || {
            if let Ok(status) = child.wait() {
                if !status.success() {
                    error!("Xwayland terminated: {}", status);
                }
            }
        });
    }
}

impl XWaylandClientData {
    /// Access user_data map for a xwayland client
    pub fn user_data(&self) -> &UserDataMap {
        &self.data_map
    }

    /// pidfd of the Xwayland process
    ///
    /// Available only on Linux; on other platforms it will return `None`.
    pub fn pidfd(&self) -> Option<BorrowedFd<'_>> {
        self.pidfd.as_ref().map(|fd| fd.as_fd())
    }
}

/// Removes the `O_CLOEXEC` flag from a `RawFd`, causing it to leak when we
/// `exec` XWayland
unsafe fn unset_cloexec(fd: RawFd) -> std::io::Result<()> {
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };

    fn reserve_display() -> (tempfile::TempDir, XWaylandDisplay) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".X11-unix")).unwrap();
        // Avoid the display numbers selected by ordinary auto-started servers.
        let display = (100..200)
            .find_map(|n| XWaylandDisplay::new_in(dir.path(), Some(n), false).ok())
            .expect("reserve an isolated X11 display");
        (dir, display)
    }

    #[test]
    fn reservation_keeps_pending_connections_and_lock_until_last_owner_drops() {
        let (dir, display) = reserve_display();
        let number = display.display_number();
        let path = dir.path().join(format!(".X11-unix/X{number}"));
        let lock = dir.path().join(format!(".X{number}-lock"));
        let retained = display.clone();
        drop(display);
        assert!(XWaylandDisplay::new_in(dir.path(), Some(number), false).is_err());
        let mut peer = UnixStream::connect(&path).unwrap();
        peer.write_all(b"pending X11 handshake").unwrap();
        // Simulate the server accepting a connection after deferred startup.
        let server = rustix::net::accept(&retained.listen_sockets()[0]).unwrap();
        let mut data = [0; 21];
        std::fs::File::from(server).read_exact(&mut data).unwrap();
        assert_eq!(&data, b"pending X11 handshake");
        drop(retained);
        assert!(!path.exists());
        assert!(!lock.exists());
        // The same address can be reserved again after the final owner exits.
        let again = XWaylandDisplay::new_in(dir.path(), Some(number), false).unwrap();
        assert_eq!(again.display_number(), number);
    }

    #[test]
    fn reservation_can_only_be_claimed_once() {
        let (_dir, display) = reserve_display();
        let claim = display.claim().unwrap();
        assert_eq!(display.claim().unwrap_err().kind(), std::io::ErrorKind::AddrInUse);
        drop(claim);
        let claim = display.claim().unwrap();
        drop(claim);
        drop(display);
        drop(_dir);
    }
}
