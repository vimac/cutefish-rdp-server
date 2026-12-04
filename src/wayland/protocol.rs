//! Client bindings for the Cutefish-private Wayland protocol.
//!
//! Upstream protocols (wl_shm, ext-image-*) use the bindings from the
//! wayland-protocols crate; only the compositor-private
//! cutefish_computer_control_v1 is generated here to keep a single source of
//! truth.

#![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
#![allow(non_upper_case_globals, non_snake_case, unused_imports)]
#![allow(missing_docs, clippy::all)]

use wayland_client;
use wayland_client::protocol::*;

pub mod __interfaces {
    use wayland_client::protocol::__interfaces::*;
    wayland_scanner::generate_interfaces!("protocols/cutefish-computer-control-v1.xml");
}
use self::__interfaces::*;

wayland_scanner::generate_client_code!("protocols/cutefish-computer-control-v1.xml");
