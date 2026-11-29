//! Linux control library for the Nuroum C40 conference camera.
//!
//! - [`protocol`]: the camera's vendor control protocol, spoken over HID
//! - [`hid`]: hidraw transport for that protocol
//! - [`v4l2`]: minimal V4L2/uvcvideo bindings (controls, extension units, mmap streaming)
//! - [`camera`]: the settings table shared by the CLI and the desktop app
//! - [`capture`]: background MJPEG capture + decode for previews
//! - [`mute`]: mute light / button reports and the system mic mute state
//! - [`profile`]: start-up profile applied whenever the camera connects
//! - [`firmware`]: firmware version check against the vendor update server
//! - [`dfu`]: firmware package download and validation, and the update installer with
//!   its safeguards (see the README's firmware section)
//! - [`daemon`]: the long-running `c40ctl daemon` (mute light sync + profile)

pub mod camera;
pub mod capture;
pub mod daemon;
pub mod dfu;
pub mod firmware;
pub mod hid;
pub mod mute;
pub mod profile;
pub mod protocol;
pub mod v4l2;
