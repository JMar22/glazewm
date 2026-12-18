use std::{
  collections::{HashMap, HashSet},
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
  },
};

use tokio::sync::mpsc;

use crate::{
  platform_event::KeybindingEvent, platform_impl, Dispatcher, Key,
};

/// Modifier key groups, where each entry maps a generic key (e.g.
/// `Key::Shift`) to all its variants (e.g. `Key::LShift`, `Key::RShift`).
///
/// `Cmd` and `Win` are treated as aliases within the same group.
const MODIFIER_GROUPS: &[(Key, &[Key])] = &[
  (Key::Shift, &[Key::Shift, Key::LShift, Key::RShift]),
  (Key::Ctrl, &[Key::Ctrl, Key::LCtrl, Key::RCtrl]),
  (Key::Alt, &[Key::Alt, Key::LAlt, Key::RAlt]),
  (
    Key::Win,
    &[
      Key::Win,
      Key::LWin,
      Key::RWin,
      Key::Cmd,
      Key::LCmd,
      Key::RCmd,
    ],
  ),
];

/// Trigger keys whose keypress was intercepted by a keybinding.
///
/// Their matching release must also be intercepted so it cannot leak into
/// a window focused by the keybinding action.
#[derive(Debug, Default)]
struct InterceptedKeypresses(Mutex<HashSet<Key>>);

impl InterceptedKeypresses {
  /// Records a trigger key whose keypress was intercepted.
  fn record(&self, key: Key) {
    let Ok(mut keys) = self.0.lock() else {
      tracing::error!("Failed to acquire lock on intercepted keypresses.");
      return;
    };

    keys.insert(key);
  }

  /// Forgets a trigger key that is pressed again.
  ///
  /// The release of an earlier keypress may have gone to an elevated
  /// window, where the keyboard hook can't see it.
  fn forget(&self, key: Key) {
    let Ok(mut keys) = self.0.lock() else {
      tracing::error!("Failed to acquire lock on intercepted keypresses.");
      return;
    };

    keys.remove(&key);
  }

  /// Returns whether a key release belongs to an intercepted keypress.
  fn intercept_release(&self, key: Key, is_keypress: bool) -> bool {
    if is_keypress {
      return false;
    }

    let Ok(mut keys) = self.0.lock() else {
      tracing::error!("Failed to acquire lock on intercepted keypresses.");
      return false;
    };

    keys.remove(&key)
  }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Keybinding {
  keys: Vec<Key>,

  /// The final key in `keys`, kept separately so that a keybinding cannot
  /// be without one.
  trigger_key: Key,
}

impl Keybinding {
  /// Creates a new keybinding from a vector of keys.
  ///
  /// # Errors
  ///
  /// Returns [`Error::InvalidKeybinding`] if the keybinding is empty.
  pub fn new(keys: Vec<Key>) -> crate::Result<Self> {
    let Some(&trigger_key) = keys.last() else {
      return Err(crate::Error::InvalidKeybinding);
    };

    Ok(Self { keys, trigger_key })
  }

  /// Returns the keys in the keybinding.
  #[must_use]
  pub fn keys(&self) -> &[Key] {
    &self.keys
  }

  /// Returns the trigger key in the keybinding.
  #[must_use]
  pub fn trigger_key(&self) -> &Key {
    &self.trigger_key
  }
}

/// A listener for system-wide keybindings.
#[derive(Debug)]
pub struct KeybindingListener {
  /// A receiver channel for outgoing keybinding events.
  event_rx: mpsc::UnboundedReceiver<KeybindingEvent>,

  /// A map of keybindings to their trigger key.
  ///
  /// The trigger key is the final key in a keybinding. For example, in
  /// the keybinding `[Key::Cmd, Key::Shift, Key::A]`, `Key::A` is the
  /// trigger key.
  keybinding_map: Arc<Mutex<HashMap<Key, Vec<Keybinding>>>>,

  /// Whether the listener is currently enabled.
  enabled: Arc<AtomicBool>,

  /// The underlying keyboard hook used to listen for key events.
  keyboard_hook: platform_impl::KeyboardHook,

  /// The same keybindings as system hotkeys, for the keypresses that the
  /// keyboard hook doesn't get to see.
  hotkey_listener: platform_impl::HotkeyListener,
}

impl KeybindingListener {
  /// Creates an instance of `KeybindingListener`.
  ///
  /// # Errors
  ///
  /// Returns an error if the keyboard hook can't be installed on the event
  /// loop thread, or if the hotkeys can't be posted to it.
  pub fn new(
    keybindings: &[Keybinding],
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();

    let keybinding_map =
      Arc::new(Mutex::new(Self::create_keybinding_map(keybindings)));

    let enabled = Arc::new(AtomicBool::new(true));

    let intercepted_keypresses =
      Arc::new(InterceptedKeypresses::default());

    let keyboard_hook = Self::create_keyboard_hook(
      keybinding_map.clone(),
      enabled.clone(),
      intercepted_keypresses.clone(),
      event_tx.clone(),
      dispatcher,
    )?;

    let hotkey_listener = platform_impl::HotkeyListener::new(
      move |keybinding| {
        // The key is released after the action, by when the focus may be
        // in a window whose keys the hook does see.
        intercepted_keypresses.record(*keybinding.trigger_key());
        let _ = event_tx.send(KeybindingEvent(keybinding));
      },
      dispatcher,
    )?;
    hotkey_listener.update(keybindings)?;

    Ok(Self {
      event_rx,
      keybinding_map,
      enabled,
      keyboard_hook,
      hotkey_listener,
    })
  }

  /// Returns the next keybinding event from the listener.
  ///
  /// This will block until a keybinding event is available.
  pub async fn next_event(&mut self) -> Option<KeybindingEvent> {
    self.event_rx.recv().await
  }

  /// Updates the keybindings for the keybinding listener.
  ///
  /// # Errors
  ///
  /// Returns an error if the hotkeys can't be posted to the event loop
  /// thread.
  ///
  /// # Panics
  ///
  /// If the internal mutex is poisoned.
  pub fn update(&self, keybindings: &[Keybinding]) -> crate::Result<()> {
    *self.keybinding_map.lock().unwrap() =
      Self::create_keybinding_map(keybindings);

    self.sync_hotkeys()
  }

  /// Enables or disables the keybinding listener.
  ///
  /// # Errors
  ///
  /// Returns an error if the hotkeys can't be posted to the event loop
  /// thread.
  ///
  /// # Panics
  ///
  /// If the internal mutex is poisoned.
  pub fn enable(&mut self, enabled: bool) -> crate::Result<()> {
    self.enabled.store(enabled, Ordering::Relaxed);
    self.sync_hotkeys()
  }

  /// Registers the current keybindings as hotkeys, or none while disabled.
  fn sync_hotkeys(&self) -> crate::Result<()> {
    let keybindings = if self.enabled.load(Ordering::Relaxed) {
      self
        .keybinding_map
        .lock()
        .unwrap()
        .values()
        .flatten()
        .cloned()
        .collect::<Vec<_>>()
    } else {
      Vec::new()
    };

    self.hotkey_listener.update(&keybindings)
  }

  /// Terminates the keybinding listener.
  ///
  /// # Errors
  ///
  /// Returns an error if `UnhookWindowsHookEx` fails, or if the hotkeys'
  /// removal can't be posted to the event loop thread.
  pub fn terminate(&mut self) -> crate::Result<()> {
    let hotkeys_result = self.hotkey_listener.terminate();
    self.keyboard_hook.terminate()?;
    hotkeys_result
  }

  /// Creates and starts the keyboard hook with the given callback.
  fn create_keyboard_hook(
    keybinding_map: Arc<Mutex<HashMap<Key, Vec<Keybinding>>>>,
    enabled: Arc<AtomicBool>,
    intercepted_keypresses: Arc<InterceptedKeypresses>,
    event_tx: mpsc::UnboundedSender<KeybindingEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<platform_impl::KeyboardHook> {
    platform_impl::KeyboardHook::new(
      move |event: platform_impl::KeyEvent| -> bool {
        if intercepted_keypresses
          .intercept_release(event.key, event.is_keypress)
        {
          return true;
        }

        if event.is_keypress {
          intercepted_keypresses.forget(event.key);
        }

        if !enabled.load(Ordering::Relaxed) || !event.is_keypress {
          return false;
        }

        let Ok(keybinding_map) = keybinding_map.lock() else {
          tracing::error!("Failed to acquire lock on keybinding map.");
          return false;
        };

        // Find keybinding candidates whose trigger key is the pressed key.
        let Some(candidates) = keybinding_map.get(&event.key) else {
          return false;
        };

        let mut cached_key_states = HashMap::new();

        // Find the matching keybindings based on the pressed keys.
        let matched_keybindings = candidates.iter().filter(|keybinding| {
          keybinding.keys().iter().all(|&key| {
            if key == event.key {
              return true;
            }

            *cached_key_states
              .entry(key)
              .or_insert_with(|| platform_impl::KeyEvent::is_key_down(key))
          })
        });

        // Find the longest matching keybinding.
        let Some(longest_keybinding) = matched_keybindings
          .max_by_key(|keybinding| keybinding.keys().len())
        else {
          return false;
        };

        // Reject if any modifier keys not in the keybinding are held.
        let has_extra_modifiers = MODIFIER_GROUPS
          .iter()
          // Filter out modifier groups that have keys in the keybinding.
          .filter(|(_, group_keys)| {
            !group_keys
              .iter()
              .any(|key| longest_keybinding.keys().contains(key))
          })
          // Use the group's "generic" key (e.g. `Key::Shift`) to check if
          // the modifier is held. This avoids lookups for `Key::LShift`
          // and `Key::RShift`.
          .any(|(generic_key, _)| {
            cached_key_states.get(generic_key).copied().unwrap_or_else(
              || platform_impl::KeyEvent::is_key_down(*generic_key),
            )
          });

        if has_extra_modifiers {
          return false;
        }

        let _ = event_tx.send(KeybindingEvent(longest_keybinding.clone()));
        intercepted_keypresses.record(event.key);

        true
      },
      dispatcher,
    )
  }

  /// Builds the keybinding map from configs.
  fn create_keybinding_map(
    keybindings: &[Keybinding],
  ) -> HashMap<Key, Vec<Keybinding>> {
    let mut keybinding_map = HashMap::new();

    for keybinding in keybindings {
      keybinding_map
        .entry(*keybinding.trigger_key())
        .or_insert_with(Vec::new)
        .push(keybinding.clone());
    }

    keybinding_map
  }
}

impl Drop for KeybindingListener {
  fn drop(&mut self) {
    let _ = self.terminate();
  }
}

#[cfg(test)]
mod tests {
  use super::InterceptedKeypresses;
  use crate::Key;

  #[test]
  fn intercepts_release_after_intercepted_keypress() {
    let intercepted_keypresses = InterceptedKeypresses::default();

    intercepted_keypresses.record(Key::H);

    assert!(!intercepted_keypresses.intercept_release(Key::H, true));
    assert!(intercepted_keypresses.intercept_release(Key::H, false));
    assert!(!intercepted_keypresses.intercept_release(Key::H, false));
  }

  #[test]
  fn passes_release_of_a_later_keypress_after_a_missed_release() {
    let intercepted_keypresses = InterceptedKeypresses::default();

    // The release went to an elevated window. The next keypress reached
    // the application, so its release has to as well.
    intercepted_keypresses.record(Key::H);
    intercepted_keypresses.forget(Key::H);

    assert!(!intercepted_keypresses.intercept_release(Key::H, false));
  }

  #[test]
  fn does_not_intercept_unrelated_key_release() {
    let intercepted_keypresses = InterceptedKeypresses::default();

    intercepted_keypresses.record(Key::H);

    assert!(!intercepted_keypresses.intercept_release(Key::J, false));
    assert!(intercepted_keypresses.intercept_release(Key::H, false));
  }
}
