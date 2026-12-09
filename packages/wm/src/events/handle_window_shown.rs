#[cfg(target_os = "windows")]
use std::time::Duration;

use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;

use crate::{
  commands::window::manage_window, traits::WindowGetters,
  user_config::UserConfig, wm_state::WmState,
};

pub fn handle_window_shown(
  native_window: NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(&native_window);

  if let Some(window) = found_window {
    info!("Window shown: {window}");

    // Update display state if window is already managed.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
    {
      window.set_display_state(DisplayState::Shown);
    } else {
      state.pending_sync.queue_container_to_redraw(window);
    }
  } else if !state.ignored_windows.contains(&native_window) {
    #[cfg(target_os = "windows")]
    remove_leftover_cloak(&native_window, state, false);

    // If the window is not managed and not explicitly ignored, manage it.
    manage_window(native_window, None, state, config)?;
  }

  Ok(())
}

/// How often the event loop retries a leftover cloak that could not come
/// off when its window was shown again.
#[cfg(target_os = "windows")]
pub const LEFTOVER_CLOAK_RETRY_INTERVAL: Duration =
  Duration::from_millis(500);

/// Failed attempts after which a leftover cloak waits for the window's
/// next show instead: a minute of retries.
#[cfg(target_os = "windows")]
const LEFTOVER_CLOAK_ATTEMPTS: u32 = 120;

/// Takes off a cloak the WM left on a window it unmanaged while the
/// window's application had it hidden. Returns whether the window is free
/// of it, including when it carried none.
///
/// Applications can flicker a window while it starts: a maximized winit
/// window is shown, hidden and shown again. So the record stays until the
/// window is really visible, which is when it has an application view.
///
/// The shell can be slow to give the view back. At a sign-in, with
/// Explorer still starting, a terminal routed to a hidden workspace was
/// shown again before its view returned; the cloak stayed on, and the WM
/// refused the window for being cloaked, leaving it invisible and
/// unmanaged. So a failure is counted, and [`retry_leftover_cloaks`]
/// tries again. A failure on a show starts the count again, so each show
/// gets its own minute of retries.
#[cfg(target_os = "windows")]
fn remove_leftover_cloak(
  native_window: &NativeWindow,
  state: &mut WmState,
  is_retry: bool,
) -> bool {
  let window_id = native_window.id();

  if !state.windows_left_cloaked.contains_key(&window_id) {
    return true;
  }

  if !native_window.has_visible_style() {
    return false;
  }

  match native_window.set_cloaked(false) {
    Ok(()) => {
      state.windows_left_cloaked.remove(&window_id);
      true
    }
    Err(err) => {
      let attempts =
        state.windows_left_cloaked.entry(window_id).or_default();
      *attempts = if is_retry { *attempts + 1 } else { 1 };

      // Only errors reach the log file, so the one that matters is an
      // error: the window stays invisible until it is shown again.
      if *attempts < LEFTOVER_CLOAK_ATTEMPTS {
        tracing::warn!("Failed to remove leftover cloak: {}", err);
      } else {
        tracing::error!(
          "Gave up removing a leftover cloak after {} attempts: {}",
          attempts,
          err
        );
      }

      false
    }
  }
}

/// Whether a record with this many failed attempts is due a retry. At 0
/// the window has not been shown again yet, and at the limit the record
/// waits for the window's next show.
#[cfg(target_os = "windows")]
fn is_due_for_retry(attempts: u32) -> bool {
  (1..LEFTOVER_CLOAK_ATTEMPTS).contains(&attempts)
}

/// Whether a leftover cloak failed to come off when its window was shown
/// again and is still due a retry.
#[cfg(target_os = "windows")]
pub fn has_leftover_cloaks_to_retry(state: &WmState) -> bool {
  state
    .windows_left_cloaked
    .values()
    .any(|attempts| is_due_for_retry(*attempts))
}

/// Tries again to take off the leftover cloaks that failed to come off
/// when their windows were shown again, and manages each window freed.
///
/// A record whose window is gone or managed by now is dropped. One whose
/// application has hidden the window again waits for the next show.
#[cfg(target_os = "windows")]
pub fn retry_leftover_cloaks(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let due = state
    .windows_left_cloaked
    .iter()
    .filter(|(_, attempts)| is_due_for_retry(**attempts))
    .map(|(window_id, _)| *window_id)
    .collect::<Vec<_>>();

  for window_id in due {
    let native_window = NativeWindow::from_handle(window_id.0);

    if !native_window.is_valid()
      || state.window_from_native(&native_window).is_some()
      || state.ignored_windows.contains(&native_window)
    {
      state.windows_left_cloaked.remove(&window_id);
    } else if !native_window.has_visible_style() {
      state.windows_left_cloaked.insert(window_id, 0);
    } else if remove_leftover_cloak(&native_window, state, true) {
      manage_window(native_window, None, state, config)?;
    }
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::{is_due_for_retry, LEFTOVER_CLOAK_ATTEMPTS};

  #[test]
  fn retries_only_failed_attempts_below_the_limit() {
    // Not shown again yet: the show event tries first.
    assert!(!is_due_for_retry(0));
    assert!(is_due_for_retry(1));
    assert!(is_due_for_retry(LEFTOVER_CLOAK_ATTEMPTS - 1));
    // Given up: the next show tries again.
    assert!(!is_due_for_retry(LEFTOVER_CLOAK_ATTEMPTS));
  }
}
