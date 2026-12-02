//! The layout the WM saves while it runs, for its next start to restore.
//!
//! Restarting the WM leaves every window open, but a new WM only knows
//! where each window sits on screen, so every one of them would land on
//! the workspace its monitor is showing. The WM therefore writes its tree
//! to a file whenever the tree changes, and the next start puts each
//! window that is still open back in its place: workspace, split, size,
//! state and focus.
//!
//! A window is named by its handle together with its process and class.
//! Windows hands a freed handle to the next window that needs one, so
//! the handle alone could pick out an unrelated window, most likely after
//! a reboot, when the same applications start in the same order.

use std::{fs, path::PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tracing::warn;
use wm_common::{TilingDirection, WindowRuleConfig, WindowState};
use wm_platform::{NativeWindow, NativeWindowWindowsExt, Rect};

use crate::{
  models::{Container, Monitor, WindowContainer, Workspace},
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  wm_state::WmState,
};

/// File the layout is saved to, beside the WM's error log.
const LAYOUT_FILE: &str = ".glzr/glazewm/window-layout.json";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedLayout {
  pub monitors: Vec<SavedMonitor>,

  /// Handle of the window that had focus, if a window had it.
  pub focused_window: Option<isize>,

  /// Name of the workspace that had focus.
  pub focused_workspace: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedMonitor {
  pub device_path: Option<String>,
  pub hardware_id: Option<String>,
  pub device_name: String,

  /// Name of the workspace the monitor was showing.
  pub displayed_workspace: Option<String>,

  pub workspaces: Vec<SavedWorkspace>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedWorkspace {
  pub name: String,
  pub tiling_direction: TilingDirection,
  pub children: Vec<SavedNode>,

  /// Handles of the workspace's windows, most recently focused first.
  pub focus_order: Vec<isize>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SavedNode {
  Split(SavedSplit),
  Window(SavedWindow),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedSplit {
  pub tiling_direction: TilingDirection,
  pub tiling_size: f32,
  pub children: Vec<SavedNode>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedWindow {
  pub handle: isize,
  pub process_id: u32,
  pub process_start_time: u64,
  pub class_name: String,
  pub state: WindowState,
  pub prev_state: Option<WindowState>,

  /// Share of its parent's tiling space. Only read for a tiling window.
  pub tiling_size: f32,

  pub floating_placement: Rect,
  pub has_custom_floating_placement: bool,

  /// Keys of the window rules already run on the window (see
  /// [`rule_key`]), so that a rule that moved it once does not move it
  /// again on the next start.
  pub done_window_rules: Vec<String>,
}

impl SavedLayout {
  /// Reads the WM's current layout.
  pub fn capture(state: &WmState) -> Self {
    let focused = state.focused_container();

    Self {
      monitors: state
        .monitors()
        .iter()
        .map(SavedMonitor::capture)
        .collect(),
      focused_window: focused
        .as_ref()
        .and_then(|container| container.as_window_container().ok())
        .map(|window| window.native().id().0),
      focused_workspace: focused
        .and_then(|container| container.workspace())
        .map(|workspace| workspace.config().name),
    }
  }

  /// Reads the saved layout. A missing file is no layout, and so is an
  /// unreadable one: the WM then starts the way it would without one.
  pub fn load() -> Option<Self> {
    let path = layout_path()?;
    let json = fs::read_to_string(&path).ok()?;

    serde_json::from_str(&json)
      .inspect_err(|err| {
        warn!(
          "Ignoring unreadable saved layout {}: {err}",
          path.display()
        );
      })
      .ok()
  }

  /// Every window in the layout.
  pub fn windows(&self) -> impl Iterator<Item = &SavedWindow> {
    self
      .monitors
      .iter()
      .flat_map(|monitor| &monitor.workspaces)
      .flat_map(|workspace| windows_in(&workspace.children))
  }
}

impl SavedMonitor {
  fn capture(monitor: &Monitor) -> Self {
    let properties = monitor.native_properties();

    Self {
      device_path: properties.device_path,
      hardware_id: properties.hardware_id,
      device_name: properties.device_name,
      displayed_workspace: monitor
        .displayed_workspace()
        .map(|workspace| workspace.config().name),
      workspaces: monitor
        .workspaces()
        .iter()
        .map(SavedWorkspace::capture)
        .collect(),
    }
  }

  /// Whether the monitor is the one this was saved from. Device paths and
  /// hardware IDs outlast a restart; a device name is only a fallback.
  pub fn is_same_monitor(&self, monitor: &Monitor) -> bool {
    let properties = monitor.native_properties();

    if let (Some(saved), Some(current)) =
      (&self.device_path, &properties.device_path)
    {
      return saved == current;
    }

    if let (Some(saved), Some(current)) =
      (&self.hardware_id, &properties.hardware_id)
    {
      return saved == current;
    }

    self.device_name == properties.device_name
  }
}

impl SavedWorkspace {
  fn capture(workspace: &Workspace) -> Self {
    let container: Container = workspace.clone().into();

    Self {
      name: workspace.config().name,
      tiling_direction: workspace.tiling_direction(),
      children: capture_children(&container),
      focus_order: workspace
        .descendant_focus_order()
        .filter_map(|descendant| descendant.as_window_container().ok())
        .map(|window| window.native().id().0)
        .collect(),
    }
  }

  /// The workspace's children without the windows that aren't open, as
  /// a valid tree, and the tiling direction it then needs.
  ///
  /// A split left with one child gives way to that child, and a split
  /// running the same way as its parent has its children spliced into the
  /// parent, in the space it held. A workspace left with a single split
  /// takes its children and its direction, as the WM itself flattens it.
  pub fn open_children(
    &self,
    is_open: &impl Fn(&SavedWindow) -> bool,
  ) -> (TilingDirection, Vec<SavedNode>) {
    let mut children =
      prune_children(&self.children, &self.tiling_direction, is_open);

    let tiling_children = children
      .iter()
      .filter(|child| child.is_tiling())
      .collect::<Vec<_>>();

    if let [SavedNode::Split(split)] = tiling_children.as_slice() {
      let direction = split.tiling_direction.clone();
      let grandchildren = split.children.clone();

      let index = children
        .iter()
        .position(SavedNode::is_tiling)
        .unwrap_or_default();

      children.splice(index..=index, grandchildren);
      return (direction, children);
    }

    (self.tiling_direction.clone(), children)
  }
}

impl SavedNode {
  fn is_tiling(&self) -> bool {
    match self {
      SavedNode::Split(_) => true,
      SavedNode::Window(window) => window.state == WindowState::Tiling,
    }
  }

  fn tiling_size(&self) -> f32 {
    match self {
      SavedNode::Split(split) => split.tiling_size,
      SavedNode::Window(window) => window.tiling_size,
    }
  }

  fn with_tiling_size(mut self, tiling_size: f32) -> Self {
    match &mut self {
      SavedNode::Split(split) => split.tiling_size = tiling_size,
      SavedNode::Window(window) => window.tiling_size = tiling_size,
    }

    self
  }
}

impl SavedWindow {
  fn capture(window: &WindowContainer) -> Option<Self> {
    let properties = window.native_properties();

    // A window whose process couldn't be named can't be told apart from
    // a later window given the same handle.
    let (process_id, process_start_time) = properties.process_identity?;

    let tiling_size = match window {
      WindowContainer::TilingWindow(window) => window.tiling_size(),
      WindowContainer::NonTilingWindow(_) => 1.0,
    };

    Some(Self {
      handle: window.native().id().0,
      process_id,
      process_start_time,
      class_name: properties.class_name,
      state: window.state(),
      prev_state: window.prev_state(),
      tiling_size,
      floating_placement: window.floating_placement(),
      has_custom_floating_placement: window
        .has_custom_floating_placement(),
      done_window_rules: window
        .done_window_rules()
        .iter()
        .filter_map(rule_key)
        .collect(),
    })
  }

  /// Whether the native window is the window this was saved from.
  pub fn is_same_window(&self, native_window: &NativeWindow) -> bool {
    native_window.id().0 == self.handle
      && native_window.process_identity().ok()
        == Some((self.process_id, self.process_start_time))
      && native_window
        .class_name()
        .is_ok_and(|class_name| class_name == self.class_name)
  }
}

/// Names a window rule by its serialized form.
///
/// A rule doesn't read back from the form it serializes to: its commands
/// serialize as structures but parse only from text. So a saved layout
/// keeps this key, and matches it against the rules in the config.
pub fn rule_key(rule: &WindowRuleConfig) -> Option<String> {
  serde_json::to_string(rule).ok()
}

/// The rules in `rules` whose keys are in `done_keys`. A rule since
/// removed from the config or changed in it is not among them, so a
/// changed rule runs again.
pub fn done_rules(
  done_keys: &[String],
  rules: &[WindowRuleConfig],
) -> Vec<WindowRuleConfig> {
  rules
    .iter()
    .filter(|rule| {
      rule_key(rule).is_some_and(|key| done_keys.contains(&key))
    })
    .cloned()
    .collect()
}

/// Saves the layout as JSON, replacing the saved file in one step so
/// that a WM killed mid-write leaves the previous layout rather than half
/// of one.
pub fn write_layout(json: &str) -> anyhow::Result<()> {
  let path = layout_path().context("Unable to get home directory.")?;

  if let Some(dir) = path.parent() {
    fs::create_dir_all(dir)?;
  }

  let temp_path = path.with_extension("json.tmp");
  fs::write(&temp_path, json)?;
  fs::rename(&temp_path, &path)?;

  Ok(())
}

fn layout_path() -> Option<PathBuf> {
  home::home_dir().map(|home| home.join(LAYOUT_FILE))
}

fn capture_children(parent: &Container) -> Vec<SavedNode> {
  parent
    .children()
    .iter()
    .filter_map(|child| match child {
      Container::Split(split) => Some(SavedNode::Split(SavedSplit {
        tiling_direction: split.tiling_direction(),
        tiling_size: split.tiling_size(),
        children: capture_children(child),
      })),
      _ => child
        .as_window_container()
        .ok()
        .and_then(|window| SavedWindow::capture(&window))
        .map(SavedNode::Window),
    })
    .collect()
}

fn windows_in(nodes: &[SavedNode]) -> Vec<&SavedWindow> {
  nodes
    .iter()
    .flat_map(|node| match node {
      SavedNode::Split(split) => windows_in(&split.children),
      SavedNode::Window(window) => vec![window],
    })
    .collect()
}

/// Drops the windows that aren't open from the children of a container
/// tiled in `direction`, keeping the tree valid (see
/// [`SavedWorkspace::open_children`]).
fn prune_children(
  nodes: &[SavedNode],
  direction: &TilingDirection,
  is_open: &impl Fn(&SavedWindow) -> bool,
) -> Vec<SavedNode> {
  nodes
    .iter()
    .flat_map(|node| match node {
      SavedNode::Window(window) => {
        if is_open(window) {
          vec![node.clone()]
        } else {
          vec![]
        }
      }
      SavedNode::Split(split) => {
        let children = prune_children(
          &split.children,
          &split.tiling_direction,
          is_open,
        );

        match children.as_slice() {
          [] => vec![],
          [only_child] => {
            let only_child =
              only_child.clone().with_tiling_size(split.tiling_size);

            // A split child of the split runs the parent's way.
            match only_child {
              SavedNode::Split(inner)
                if inner.tiling_direction == *direction =>
              {
                splice(&inner, inner.tiling_size)
              }
              _ => vec![only_child],
            }
          }
          _ if split.tiling_direction == *direction => splice(
            &SavedSplit {
              children,
              ..split.clone()
            },
            split.tiling_size,
          ),
          _ => vec![SavedNode::Split(SavedSplit {
            children,
            ..split.clone()
          })],
        }
      }
    })
    .collect()
}

/// The children of `split`, sized to share the space the split held.
fn splice(split: &SavedSplit, tiling_size: f32) -> Vec<SavedNode> {
  let total = split
    .children
    .iter()
    .map(SavedNode::tiling_size)
    .sum::<f32>();

  split
    .children
    .iter()
    .map(|child| {
      let share = if total > 0.0 {
        child.tiling_size() / total
      } else {
        1.0
      };

      child.clone().with_tiling_size(tiling_size * share)
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use wm_common::{
    FullscreenStateConfig, TilingDirection, WindowRuleConfig, WindowState,
  };
  use wm_platform::{NativeWindow, NativeWindowWindowsExt, Rect};

  use super::{
    capture_children, done_rules, rule_key, SavedLayout, SavedMonitor,
    SavedNode, SavedSplit, SavedWindow, SavedWorkspace,
  };
  use crate::{
    models::{NonTilingWindow, SplitContainer, TilingWindow, Workspace},
    traits::WindowGetters,
  };

  const HORIZONTAL: TilingDirection = TilingDirection::Horizontal;
  const VERTICAL: TilingDirection = TilingDirection::Vertical;

  fn saved_window(
    handle: isize,
    state: WindowState,
    tiling_size: f32,
  ) -> SavedWindow {
    SavedWindow {
      handle,
      process_id: 1,
      process_start_time: 2,
      class_name: "Class".to_string(),
      state,
      prev_state: None,
      tiling_size,
      floating_placement: Rect::from_xy(0, 0, 100, 100),
      has_custom_floating_placement: false,
      done_window_rules: vec![],
    }
  }

  fn tiling(handle: isize, tiling_size: f32) -> SavedNode {
    SavedNode::Window(saved_window(
      handle,
      WindowState::Tiling,
      tiling_size,
    ))
  }

  fn fullscreen(handle: isize) -> SavedNode {
    SavedNode::Window(saved_window(
      handle,
      WindowState::Fullscreen(FullscreenStateConfig::default()),
      1.0,
    ))
  }

  fn split(
    tiling_direction: TilingDirection,
    tiling_size: f32,
    children: Vec<SavedNode>,
  ) -> SavedNode {
    SavedNode::Split(SavedSplit {
      tiling_direction,
      tiling_size,
      children,
    })
  }

  fn workspace(
    tiling_direction: TilingDirection,
    children: Vec<SavedNode>,
  ) -> SavedWorkspace {
    SavedWorkspace {
      name: "1".to_string(),
      tiling_direction,
      children,
      focus_order: vec![],
    }
  }

  /// The tree as `(handle, size)` leaves, with splits as their direction
  /// and size around their children.
  fn shape(nodes: &[SavedNode]) -> String {
    nodes
      .iter()
      .map(|node| match node {
        SavedNode::Window(window) => {
          format!("{}:{}", window.handle, window.tiling_size)
        }
        SavedNode::Split(split) => format!(
          "{:?}:{}[{}]",
          split.tiling_direction,
          split.tiling_size,
          shape(&split.children)
        ),
      })
      .collect::<Vec<_>>()
      .join(" ")
  }

  fn open_children(
    saved: &SavedWorkspace,
    closed: &[isize],
  ) -> (TilingDirection, String) {
    let (direction, children) =
      saved.open_children(&|window: &SavedWindow| {
        !closed.contains(&window.handle)
      });

    (direction, shape(&children))
  }

  #[test]
  fn keeps_a_tree_whose_windows_are_all_open() {
    let saved = workspace(
      HORIZONTAL,
      vec![
        tiling(1, 0.5),
        split(VERTICAL, 0.5, vec![tiling(2, 0.5), tiling(3, 0.5)]),
      ],
    );

    assert_eq!(
      open_children(&saved, &[]),
      (HORIZONTAL, "1:0.5 Vertical:0.5[2:0.5 3:0.5]".to_string())
    );
  }

  #[test]
  fn a_split_left_with_one_window_gives_way_to_it() {
    let saved = workspace(
      HORIZONTAL,
      vec![
        tiling(1, 0.5),
        split(VERTICAL, 0.5, vec![tiling(2, 0.5), tiling(3, 0.5)]),
      ],
    );

    assert_eq!(
      open_children(&saved, &[3]),
      (HORIZONTAL, "1:0.5 2:0.5".to_string())
    );
  }

  #[test]
  fn a_split_running_the_parents_way_is_spliced_into_its_space() {
    let saved = workspace(
      HORIZONTAL,
      vec![
        tiling(1, 0.5),
        split(
          VERTICAL,
          0.5,
          vec![
            tiling(2, 0.5),
            split(HORIZONTAL, 0.5, vec![tiling(3, 0.25), tiling(4, 0.75)]),
          ],
        ),
      ],
    );

    assert_eq!(
      open_children(&saved, &[2]),
      (HORIZONTAL, "1:0.5 3:0.125 4:0.375".to_string())
    );
  }

  #[test]
  fn an_emptied_split_is_dropped() {
    let saved = workspace(
      HORIZONTAL,
      vec![
        tiling(1, 0.5),
        tiling(2, 0.25),
        split(VERTICAL, 0.25, vec![tiling(3, 0.5), tiling(4, 0.5)]),
      ],
    );

    assert_eq!(
      open_children(&saved, &[3, 4]),
      (HORIZONTAL, "1:0.5 2:0.25".to_string())
    );
  }

  #[test]
  fn a_workspace_left_with_one_split_takes_its_direction() {
    let saved = workspace(
      HORIZONTAL,
      vec![
        fullscreen(9),
        tiling(1, 0.5),
        split(VERTICAL, 0.5, vec![tiling(2, 0.5), tiling(3, 0.5)]),
      ],
    );

    assert_eq!(
      open_children(&saved, &[1]),
      (VERTICAL, "9:1 2:0.5 3:0.5".to_string())
    );
  }

  #[test]
  fn closed_non_tiling_windows_are_dropped() {
    let saved = workspace(
      HORIZONTAL,
      vec![fullscreen(7), fullscreen(8), tiling(1, 1.0)],
    );

    assert_eq!(
      open_children(&saved, &[7]),
      (HORIZONTAL, "8:1 1:1".to_string())
    );
  }

  #[test]
  fn done_rules_are_matched_against_the_config() {
    let rules = serde_json::from_str::<Vec<WindowRuleConfig>>(
      r#"[
        {"commands": ["move --workspace 1"],
         "match": [{"window_process": {"equals": "firefox"}}]},
        {"commands": ["move --workspace 2"],
         "match": [{"window_title": {"regex": "Workspace 2"}}],
         "run_once": false}
      ]"#,
    )
    .unwrap();

    let mut window = saved_window(1, WindowState::Tiling, 1.0);
    window.done_window_rules = vec![rule_key(&rules[0]).unwrap()];

    // The key survives the layout being written and read back.
    let json = serde_json::to_string(&window).unwrap();
    let window = serde_json::from_str::<SavedWindow>(&json).unwrap();

    assert_eq!(
      done_rules(&window.done_window_rules, &rules),
      [rules[0].clone()]
    );

    let mut changed = rules[0].clone();
    changed.run_once = false;

    assert_eq!(done_rules(&window.done_window_rules, &[changed]), []);
  }

  #[test]
  fn a_layout_reads_back_as_written() {
    let layout = SavedLayout {
      monitors: vec![SavedMonitor {
        device_path: Some("path".to_string()),
        hardware_id: None,
        device_name: "\\\\.\\DISPLAY1".to_string(),
        displayed_workspace: Some("2".to_string()),
        workspaces: vec![workspace(
          HORIZONTAL,
          vec![
            fullscreen(9),
            split(VERTICAL, 1.0, vec![tiling(2, 0.5), tiling(3, 0.5)]),
          ],
        )],
      }],
      focused_window: Some(2),
      focused_workspace: Some("1".to_string()),
    };

    let json = serde_json::to_string(&layout).unwrap();
    let read_back = serde_json::from_str::<SavedLayout>(&json).unwrap();

    assert_eq!(read_back, layout);
    assert_eq!(
      read_back
        .windows()
        .map(|window| window.handle)
        .collect::<Vec<_>>(),
      vec![9, 2, 3]
    );
  }

  /// Gives the window the process identity a real window gets on being
  /// managed, which mocks lack.
  fn name_process(window: &impl WindowGetters) {
    window.update_native_properties(|properties| {
      properties.process_identity = Some((1, 2));
    });
  }

  #[test]
  fn captures_splits_sizes_and_states() {
    let first = TilingWindow::mock()
      .native(NativeWindow::from_handle(1))
      .tiling_size(0.5)
      .call();
    let second = TilingWindow::mock()
      .native(NativeWindow::from_handle(2))
      .call();
    let third = TilingWindow::mock()
      .native(NativeWindow::from_handle(3))
      .call();
    let unnamed = NonTilingWindow::mock()
      .native(NativeWindow::from_handle(4))
      .call();
    let fullscreen = NonTilingWindow::mock()
      .native(NativeWindow::from_handle(5))
      .state(WindowState::Fullscreen(FullscreenStateConfig::default()))
      .call();

    name_process(&first);
    name_process(&second);
    name_process(&third);
    name_process(&fullscreen);

    let split = SplitContainer::mock()
      .tiling_direction(VERTICAL)
      .tiling_containers(vec![second.into(), third.into()])
      .call();

    let workspace = Workspace::mock()
      .tiling_containers(vec![first.into(), split.into()])
      .non_tiling_windows(vec![unnamed, fullscreen])
      .call();

    let children = capture_children(&workspace.into());

    // The window whose process couldn't be named is left out.
    assert_eq!(shape(&children), "1:0.5 Vertical:0.5[2:0.5 3:0.5] 5:1");
    assert!(matches!(
      &children[2],
      SavedNode::Window(window)
        if matches!(window.state, WindowState::Fullscreen(_))
    ));
  }
}
