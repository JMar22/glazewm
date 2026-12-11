use wm_common::WindowState;
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;

use super::set_focused_descendant;
use crate::{
  models::{Container, WindowContainer},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Direction in which to cycle through windows.
#[derive(Clone, Copy)]
pub enum FocusCycleDirection {
  Next,
  Previous,
}

/// Focuses the next or previous window with the same state in the current
/// workspace, restoring it if it is minimized.
///
/// Window order is based on the container tree and wraps at both ends.
pub fn focus_window_in_cycle(
  origin_container: &Container,
  direction: FocusCycleDirection,
  state: &mut WmState,
  config: &UserConfig,
) {
  let restore_state = WindowState::default_from_config(&config.value);

  if let Some(focus_target) =
    window_cycle_target(origin_container, direction, &restore_state)
  {
    focus_restoring_minimized(&focus_target, state);
  }
}

/// Focuses a container, first restoring it if it is a minimized window.
///
/// The restore is the one alt-tab does, so the window comes back the way
/// it was minimized (maximized or not), and the minimize-ended event that
/// follows returns it to its previous state in the WM.
pub fn focus_restoring_minimized(
  focus_target: &Container,
  state: &mut WmState,
) {
  #[cfg(target_os = "windows")]
  if let Ok(window) = focus_target.as_window_container() {
    // Gated on the native state as well: restoring a window that is not
    // minimized would take it out of maximized.
    if window.state() == WindowState::Minimized
      && window.native().is_minimized()
    {
      if let Err(err) = window.native().restore(None) {
        tracing::warn!("Failed to restore minimized window: {err}");
      }
    }
  }

  set_focused_descendant(focus_target, None);
  state.pending_sync.queue_focus_change().queue_cursor_jump();
}

/// Gets the next or previous window with the same state in the current
/// workspace.
///
/// A minimized window counts as the state it returns to when restored:
/// its previous state, or `restore_state` if it has none. So cycling
/// reaches windows that "Show desktop" or the user minimized, and it can
/// start from one, which is where focus is left once every window on the
/// workspace is minimized. From a minimized window with no other window
/// to go to, the window itself is the target, so that it comes back.
///
/// Returns `None` when the origin is not a window, or when it is not
/// minimized and there is no other window with the same state.
pub fn window_cycle_target(
  origin_container: &Container,
  direction: FocusCycleDirection,
  restore_state: &WindowState,
) -> Option<Container> {
  let origin_window = origin_container.as_window_container().ok()?;
  let origin_state = cycle_state(&origin_window, restore_state);
  let workspace = origin_window.workspace()?;

  let windows = workspace
    .descendants()
    .filter(|container| {
      container.as_window_container().is_ok_and(|window| {
        cycle_state(&window, restore_state).is_same_state(&origin_state)
      })
    })
    .collect::<Vec<_>>();

  if windows.len() < 2 {
    return (origin_window.state() == WindowState::Minimized)
      .then(|| origin_container.clone());
  }

  let origin_index = windows
    .iter()
    .position(|window| window.id() == origin_container.id())?;

  let target_index = match direction {
    FocusCycleDirection::Next => (origin_index + 1) % windows.len(),
    FocusCycleDirection::Previous => {
      origin_index.checked_sub(1).unwrap_or(windows.len() - 1)
    }
  };

  windows.get(target_index).cloned()
}

/// Gets the state a window is cycled as: its own, or for a minimized
/// window the state a restore returns it to (the same fallback as
/// `handle_window_minimize_ended`).
fn cycle_state(
  window: &WindowContainer,
  restore_state: &WindowState,
) -> WindowState {
  match window.state() {
    WindowState::Minimized => {
      window.prev_state().unwrap_or_else(|| restore_state.clone())
    }
    state => state,
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{
    FloatingStateConfig, FullscreenStateConfig, WindowState,
  };

  use super::{window_cycle_target, FocusCycleDirection};
  use crate::{
    models::{Container, NonTilingWindow, Workspace},
    traits::{CommonGetters, WindowGetters},
  };

  fn fullscreen() -> WindowState {
    WindowState::Fullscreen(FullscreenStateConfig::default())
  }

  fn floating() -> WindowState {
    WindowState::Floating(FloatingStateConfig::default())
  }

  fn fullscreen_window() -> NonTilingWindow {
    NonTilingWindow::mock().state(fullscreen()).call()
  }

  /// A window minimized from `prev_state`, or with no previous state.
  fn minimized_window(prev_state: Option<WindowState>) -> NonTilingWindow {
    let window =
      NonTilingWindow::mock().state(WindowState::Minimized).call();

    if let Some(prev_state) = prev_state {
      window.set_prev_state(prev_state);
    }

    window
  }

  fn target_id(
    origin: &NonTilingWindow,
    direction: FocusCycleDirection,
  ) -> Option<uuid::Uuid> {
    let origin: Container = origin.clone().into();

    window_cycle_target(&origin, direction, &fullscreen())
      .map(|window| window.id())
  }

  #[test]
  fn cycles_fullscreen_windows_and_wraps() {
    let first = fullscreen_window();
    let second = fullscreen_window();
    let third = fullscreen_window();

    Workspace::mock()
      .non_tiling_windows(vec![
        first.clone(),
        second.clone(),
        third.clone(),
      ])
      .call();

    assert_eq!(
      target_id(&third, FocusCycleDirection::Next),
      Some(first.id())
    );
    assert_eq!(
      target_id(&first, FocusCycleDirection::Previous),
      Some(third.id())
    );
  }

  #[test]
  fn skips_windows_with_a_different_state() {
    let first = fullscreen_window();
    let floating = NonTilingWindow::mock().state(floating()).call();
    let second = fullscreen_window();

    Workspace::mock()
      .non_tiling_windows(vec![first.clone(), floating, second.clone()])
      .call();

    assert_eq!(
      target_id(&first, FocusCycleDirection::Next),
      Some(second.id())
    );
  }

  #[test]
  fn does_nothing_without_another_window_in_the_same_state() {
    let fullscreen = fullscreen_window();
    let floating = NonTilingWindow::mock().state(floating()).call();

    Workspace::mock()
      .non_tiling_windows(vec![fullscreen.clone(), floating])
      .call();

    assert!(target_id(&fullscreen, FocusCycleDirection::Next).is_none());
  }

  #[test]
  fn reaches_a_window_minimized_from_the_same_state() {
    let shown = fullscreen_window();
    let minimized = minimized_window(Some(fullscreen()));
    let minimized_floating = minimized_window(Some(floating()));

    Workspace::mock()
      .non_tiling_windows(vec![
        shown.clone(),
        minimized_floating,
        minimized.clone(),
      ])
      .call();

    assert_eq!(
      target_id(&shown, FocusCycleDirection::Next),
      Some(minimized.id())
    );
    assert_eq!(
      target_id(&minimized, FocusCycleDirection::Next),
      Some(shown.id())
    );
  }

  /// "Show desktop" minimizes every window and leaves focus on one of
  /// them.
  #[test]
  fn cycles_from_a_minimized_window_when_all_are_minimized() {
    let first = minimized_window(Some(fullscreen()));
    let second = minimized_window(Some(fullscreen()));

    Workspace::mock()
      .non_tiling_windows(vec![first.clone(), second.clone()])
      .call();

    assert_eq!(
      target_id(&first, FocusCycleDirection::Next),
      Some(second.id())
    );
    assert_eq!(
      target_id(&first, FocusCycleDirection::Previous),
      Some(second.id())
    );
  }

  #[test]
  fn targets_a_lone_minimized_window_itself() {
    let minimized = minimized_window(Some(fullscreen()));
    let floating = NonTilingWindow::mock().state(floating()).call();

    Workspace::mock()
      .non_tiling_windows(vec![minimized.clone(), floating])
      .call();

    assert_eq!(
      target_id(&minimized, FocusCycleDirection::Next),
      Some(minimized.id())
    );
  }

  #[test]
  fn counts_a_minimized_window_without_a_previous_state_as_the_default() {
    let shown = fullscreen_window();
    let minimized = minimized_window(None);

    Workspace::mock()
      .non_tiling_windows(vec![shown.clone(), minimized.clone()])
      .call();

    assert_eq!(
      target_id(&shown, FocusCycleDirection::Next),
      Some(minimized.id())
    );
  }
}
