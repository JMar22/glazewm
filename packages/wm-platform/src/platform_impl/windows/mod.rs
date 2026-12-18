pub(crate) mod com;
mod display;
mod display_listener;
mod event_loop;
mod hotkey_listener;
mod keyboard_hook;
mod mouse_listener;
mod native_window;
mod shutdown_order;
mod single_instance;
mod window_listener;

pub(crate) use display::*;
pub(crate) use display_listener::*;
pub(crate) use event_loop::*;
pub(crate) use hotkey_listener::*;
pub(crate) use keyboard_hook::*;
pub(crate) use mouse_listener::*;
pub(crate) use native_window::*;
pub(crate) use shutdown_order::*;
pub(crate) use single_instance::*;
pub(crate) use window_listener::*;

/// Size of `T` as the `u32` byte count that Win32 size fields and
/// parameters take.
pub(crate) fn size_of_u32<T>() -> crate::Result<u32> {
  Ok(u32::try_from(std::mem::size_of::<T>())?)
}
