use std::collections::{HashMap, HashSet};

use anyhow::Context;
use wm_common::{WindowRuleEvent, WmEvent};
use wm_platform::NativeWindow;

use crate::{
  commands::{
    container::{
      attach_container, detach_container, flatten_split_container,
      set_focused_descendant,
    },
    window::{restore_window, run_window_rules},
    workspace::{activate_workspace, deactivate_workspace},
  },
  models::{
    Container, Monitor, SplitContainer, TilingContainer, WindowContainer,
    Workspace,
  },
  saved_layout::{SavedLayout, SavedMonitor, SavedNode, SavedWindow},
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Puts the windows that are still open back where `layout` had them:
/// on their workspace and monitor, in their split and share of it, in
/// their state, and in their focus order. Each monitor goes back to the
/// workspace it was showing.
///
/// Returns the windows the layout doesn't hold, for the caller to manage
/// as new, and the container to focus. A layout that holds none of the
/// open windows was saved in an earlier session and changes nothing.
pub fn restore_layout(
  layout: &SavedLayout,
  native_windows: Vec<NativeWindow>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<(Vec<NativeWindow>, Option<Container>)> {
  let (mut open, other_natives) = partition_saved(layout, native_windows);

  if open.is_empty() {
    return Ok((other_natives, None));
  }

  let open_handles = open.keys().copied().collect::<HashSet<_>>();
  let mut restored = Vec::new();

  for saved_monitor in &layout.monitors {
    restore_monitor(
      saved_monitor,
      &open_handles,
      &mut open,
      &mut restored,
      state,
      config,
    )?;
  }

  // Window rules the windows haven't run yet, such as one added to the
  // config since, still apply.
  for window in restored {
    if window.is_detached() {
      continue;
    }

    if let Some(window) =
      run_window_rules(window, &WindowRuleEvent::Manage, state, config)?
    {
      state.emit_event(WmEvent::WindowManaged {
        managed_window: window.to_dto()?,
      });
    }
  }

  show_saved_workspaces(layout, state)?;

  Ok((other_natives, saved_focus(layout, state)))
}

/// Splits the open windows into those the layout holds, by handle, and
/// the rest.
fn partition_saved(
  layout: &SavedLayout,
  native_windows: Vec<NativeWindow>,
) -> (HashMap<isize, NativeWindow>, Vec<NativeWindow>) {
  let saved_windows = layout
    .windows()
    .map(|window| (window.handle, window))
    .collect::<HashMap<_, _>>();

  let (saved_natives, other_natives): (Vec<_>, Vec<_>) =
    native_windows.into_iter().partition(|native| {
      saved_windows
        .get(&native.id().0)
        .is_some_and(|saved| saved.is_same_window(native))
    });

  let saved_natives = saved_natives
    .into_iter()
    .map(|native| (native.id().0, native))
    .collect();

  (saved_natives, other_natives)
}

/// Restores the workspaces of one saved monitor. A monitor that is gone
/// hands its workspaces to the first one.
fn restore_monitor(
  saved_monitor: &SavedMonitor,
  open_handles: &HashSet<isize>,
  open: &mut HashMap<isize, NativeWindow>,
  restored: &mut Vec<WindowContainer>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let monitor = state
    .monitors()
    .into_iter()
    .find(|monitor| saved_monitor.is_same_monitor(monitor))
    .or_else(|| state.monitors().into_iter().next())
    .context("No monitor.")?;

  let is_open =
    |window: &SavedWindow| open_handles.contains(&window.handle);

  for saved_workspace in &saved_monitor.workspaces {
    let (tiling_direction, children) =
      saved_workspace.open_children(&is_open);

    let is_displayed = saved_monitor.displayed_workspace.as_ref()
      == Some(&saved_workspace.name);

    if children.is_empty() && !is_displayed {
      continue;
    }

    let Some(workspace) =
      workspace_for(&saved_workspace.name, &monitor, state, config)?
    else {
      continue;
    };

    if workspace.tiling_children().next().is_none() {
      workspace.set_tiling_direction(tiling_direction);
    }

    restore_children(
      &workspace.clone().into(),
      &children,
      open,
      restored,
      state,
      config,
    )?;

    remove_degenerate_splits(&workspace)?;

    for handle in saved_workspace.focus_order.iter().rev() {
      let window = restored
        .iter()
        .find(|window| window.native().id().0 == *handle);

      if let Some(window) = window {
        set_focused_descendant(
          &window.clone().into(),
          Some(&workspace.clone().into()),
        );
      }
    }
  }

  Ok(())
}

/// Shows the workspace each monitor was showing, and deactivates the
/// workspaces the WM activated on its way that are left empty and hidden,
/// such as the one each monitor started out showing.
fn show_saved_workspaces(
  layout: &SavedLayout,
  state: &mut WmState,
) -> anyhow::Result<()> {
  for saved_monitor in &layout.monitors {
    let displayed_workspace = saved_monitor
      .displayed_workspace
      .as_deref()
      .and_then(|name| state.workspace_by_name(name));

    if let Some(workspace) = displayed_workspace {
      let workspace: Container = workspace.into();
      set_focused_descendant(&workspace, Some(&workspace));
    }
  }

  for workspace in state.workspaces() {
    if !workspace.has_children()
      && !workspace.is_displayed()
      && !workspace.config().keep_alive
    {
      deactivate_workspace(&workspace, state)?;
    }
  }

  for workspace in state.workspaces() {
    state.pending_sync.queue_container_to_redraw(workspace);
  }

  Ok(())
}

/// The window that had focus, or else the workspace that had it.
fn saved_focus(
  layout: &SavedLayout,
  state: &WmState,
) -> Option<Container> {
  layout
    .focused_window
    .and_then(|handle| {
      state
        .windows()
        .into_iter()
        .find(|window| window.native().id().0 == handle)
    })
    .map(Into::into)
    .or_else(|| {
      layout
        .focused_workspace
        .as_deref()
        .and_then(|name| state.workspace_by_name(name))
        .map(Into::into)
    })
}

/// Gets the workspace named `name`, activating it on `monitor` if it
/// isn't active. A workspace no longer in the config has nowhere to go.
fn workspace_for(
  name: &str,
  monitor: &Monitor,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<Option<Workspace>> {
  if let Some(workspace) = state.workspace_by_name(name) {
    return Ok(Some(workspace));
  }

  if !config
    .value
    .workspaces
    .iter()
    .any(|workspace| workspace.name == name)
  {
    return Ok(None);
  }

  activate_workspace(Some(name), Some(monitor.clone()), state, config)?;
  Ok(state.workspace_by_name(name))
}

/// Builds `nodes` under `parent`, taking each window from `open`, and
/// shares the parent's tiling space among them as it was shared.
fn restore_children(
  parent: &Container,
  nodes: &[SavedNode],
  open: &mut HashMap<isize, NativeWindow>,
  restored: &mut Vec<WindowContainer>,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut sized = Vec::<(TilingContainer, f32)>::new();

  for node in nodes {
    match node {
      SavedNode::Split(saved) => {
        let split = SplitContainer::new(
          saved.tiling_direction.clone(),
          config.value.gaps.clone(),
        );

        attach_container(&split.clone().into(), parent, None)?;

        restore_children(
          &split.clone().into(),
          &saved.children,
          open,
          restored,
          state,
          config,
        )?;

        sized.push((split.into(), saved.tiling_size));
      }
      SavedNode::Window(saved) => {
        let Some(native) = open.remove(&saved.handle) else {
          continue;
        };

        if let Some(window) =
          restore_window(native, saved, parent, state, config)?
        {
          if let WindowContainer::TilingWindow(tiling) = &window {
            sized.push((tiling.clone().into(), saved.tiling_size));
          }

          restored.push(window);
        }
      }
    }
  }

  let total = sized.iter().map(|(_, size)| size).sum::<f32>();

  if total > 0.0 {
    for (container, size) in &sized {
      container.set_tiling_size(size / total);
    }
  }

  Ok(())
}

/// Removes the splits a window that could not be managed again left
/// empty, and flattens those it left with one child.
fn remove_degenerate_splits(workspace: &Workspace) -> anyhow::Result<()> {
  // Innermost first, since each step can change its ancestors.
  let splits = workspace
    .descendants()
    .filter_map(|descendant| descendant.as_split().cloned())
    .collect::<Vec<_>>();

  for split in splits.iter().rev() {
    if split.is_detached() {
      continue;
    }

    match split.child_count() {
      0 => detach_container(&split.clone().into())?,
      1 => flatten_split_container(split)?,
      _ => {}
    }
  }

  Ok(())
}
