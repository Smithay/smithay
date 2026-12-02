// Allow in this module because of existing usage
#![allow(clippy::uninlined_format_args)]
//! XWayland utilities
//!
//! This module contains helpers to manage XWayland from your compositor, in order
//! to support running X11 apps.
//!
//! To start Xwayland on demand, reserve an X11 display with
//! [`XWaylandDisplay`], watch its listening sockets, and start the server with
//! [`XWaylandDisplay::spawn`] or
//! [`XWaylandDisplay::spawn_with_inherited_env`]. The reservation can be kept
//! across server restarts, so `DISPLAY` stays stable.
//!
//! The [`XWayland`] struct represents a running XWayland instance. Dropping it
//! will shutdown XWayland. For an eagerly started server, it is the starting
//! point.
//!
//! You need to provide an implementation of a X11 Window Manager for XWayland to
//! function properly. You'll need to treat XWayland (and all its X11 apps) as one
//! special client, and play the role of an X11 Window Manager.
//!
//! Smithay does not provide any helper for doing that yet, but it is planned.
mod x11_sockets;
mod xserver;
pub mod xwm;

pub use self::xserver::{XWayland, XWaylandClientData, XWaylandDisplay, XWaylandEvent};
pub use self::xwm::{X11Surface, X11Wm, XwmHandler};
