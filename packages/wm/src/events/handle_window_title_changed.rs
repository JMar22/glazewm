use tracing::info;
use wm_common::WindowRuleEvent;
use wm_platform::NativeWindow;

#[cfg(target_os = "windows")]
use crate::commands::general::remove_hidden_taskbar_tab;
use crate::{
  commands::window::run_window_rules, traits::WindowGetters,
  user_config::UserConfig, wm_state::WmState,
};

pub fn handle_window_title_changed(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    info!("Window title changed: {window}");

    let title = window.native().title();

    window.update_native_properties(|properties| {
      properties.title = title;
    });

    // The shell can add a taskbar tab for a window the WM has hidden when
    // the window changes its title. Thunderbird cloaks its new window
    // itself until it has drawn, and the shell skips a window that is
    // cloaked when it is created, so the tab removal the WM sends when it
    // hides the window has no tab to remove. The window's first title
    // change then has the shell add the tab, which stayed on the displayed
    // workspace's taskbar until the window was next redrawn.
    #[cfg(target_os = "windows")]
    remove_hidden_taskbar_tab(&window, config);

    // Run window rules for title change events.
    run_window_rules(
      window,
      &WindowRuleEvent::TitleChange,
      state,
      config,
    )?;
  }

  Ok(())
}
