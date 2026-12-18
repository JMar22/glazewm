use std::{
  collections::HashMap,
  sync::{Arc, Mutex},
};

use windows::Win32::{
  Foundation::HWND,
  UI::{
    Input::KeyboardAndMouse::{
      RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT,
      MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    },
    WindowsAndMessaging::WM_HOTKEY,
  },
};

use crate::{Dispatcher, DispatcherExtWindows, Key, KeyCode, Keybinding};

/// A key combination in the form `RegisterHotKey` takes it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Hotkey {
  /// `MOD_*` flags of the modifiers to hold.
  modifiers: u16,

  /// Virtual-key code of the trigger key.
  vk_code: u16,
}

impl Hotkey {
  /// Gets the hotkey equivalent to a keybinding.
  ///
  /// Returns `None` for a keybinding that a hotkey can't express: one that
  /// tells the left and right modifiers apart, or that holds down a key
  /// other than a modifier.
  fn from_keybinding(keybinding: &Keybinding) -> Option<Self> {
    let trigger_key = *keybinding.trigger_key();

    let modifiers = keybinding
      .keys()
      .iter()
      .filter(|&&key| key != trigger_key)
      .try_fold(HOT_KEY_MODIFIERS(0), |modifiers, key| {
        let modifier = match key {
          Key::Alt => MOD_ALT,
          Key::Ctrl => MOD_CONTROL,
          Key::Shift => MOD_SHIFT,
          Key::Win | Key::Cmd => MOD_WIN,
          _ => return None,
        };

        Some(modifiers | modifier)
      })?;

    Some(Self {
      modifiers: u16::try_from(modifiers.0).ok()?,
      vk_code: KeyCode::try_from(trigger_key).ok()?.0,
    })
  }

  /// Reads the hotkey that was pressed from the `lParam` of a `WM_HOTKEY`
  /// message: the modifiers in its low word and the key in its high word.
  fn from_message(lparam: isize) -> Option<Self> {
    Some(Self {
      modifiers: u16::try_from(lparam & 0xFFFF).ok()?,
      vk_code: u16::try_from((lparam >> 16) & 0xFFFF).ok()?,
    })
  }
}

/// Registered hotkeys, each with its `RegisterHotKey` ID and the keybinding
/// it stands for.
type RegisteredHotkeys = HashMap<Hotkey, (i32, Keybinding)>;

/// Receives keybindings as system hotkeys when the keyboard hook can't.
///
/// Windows doesn't pass the keys typed into an elevated window, such as
/// Task Manager, to the low-level hook of a process that isn't elevated.
/// It does deliver that process's registered hotkeys, and lets it set the
/// foreground window in response.
///
/// The hook runs before hotkeys are looked up and swallows the keypresses
/// it matches, so a keybinding never arrives through both.
pub(crate) struct HotkeyListener {
  registered: Arc<Mutex<RegisteredHotkeys>>,
  callback_id: Option<usize>,
  dispatcher: Dispatcher,
}

impl HotkeyListener {
  /// Creates an instance of `HotkeyListener` without any hotkeys.
  ///
  /// The callback is called on the event loop thread with the keybinding
  /// of each hotkey that is pressed.
  pub(crate) fn new<F>(
    callback: F,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self>
  where
    F: Fn(Keybinding) + Send + 'static,
  {
    let registered = Arc::new(Mutex::new(RegisteredHotkeys::new()));

    let hotkeys = registered.clone();
    let callback_id = dispatcher.register_wndproc_callback(Box::new(
      move |_hwnd, message, _wparam, lparam| {
        if message != WM_HOTKEY {
          return None;
        }

        // A hotkey pressed just before it was unregistered can still be in
        // the message queue. It is no longer in the map, so it's dropped.
        let keybinding = Hotkey::from_message(lparam).and_then(|hotkey| {
          let hotkeys = hotkeys.lock().ok()?;
          hotkeys
            .get(&hotkey)
            .map(|(_, keybinding)| keybinding.clone())
        });

        if let Some(keybinding) = keybinding {
          callback(keybinding);
        }

        Some(0)
      },
    ))?;

    Ok(Self {
      registered,
      callback_id: Some(callback_id),
      dispatcher: dispatcher.clone(),
    })
  }

  /// Replaces the registered hotkeys with those of the given keybindings.
  pub(crate) fn update(
    &self,
    keybindings: &[Keybinding],
  ) -> crate::Result<()> {
    let hotkeys = keybindings
      .iter()
      .filter_map(|keybinding| {
        Some((Hotkey::from_keybinding(keybinding)?, keybinding.clone()))
      })
      .collect::<HashMap<_, _>>();

    let registered = self.registered.clone();
    let message_window = self.dispatcher.message_window_handle();

    // Only the thread that created a window can register hotkeys for it.
    self.dispatcher.dispatch_async(move || {
      let Ok(mut registered) = registered.lock() else {
        tracing::error!("Failed to acquire lock on registered hotkeys.");
        return;
      };

      for (_, (id, _)) in registered.drain() {
        if let Err(err) =
          unsafe { UnregisterHotKey(HWND(message_window), id) }
        {
          tracing::warn!("Failed to unregister hotkey: {err}");
        }
      }

      for (id, (hotkey, keybinding)) in (0..).zip(hotkeys) {
        let result = unsafe {
          RegisterHotKey(
            HWND(message_window),
            id,
            HOT_KEY_MODIFIERS(hotkey.modifiers.into()),
            hotkey.vk_code.into(),
          )
        };

        // Another application can own the hotkey. The keybinding then
        // works everywhere but in elevated windows.
        match result {
          Ok(()) => {
            registered.insert(hotkey, (id, keybinding));
          }
          Err(err) => tracing::warn!(
            "Failed to register hotkey for {:?}: {err}",
            keybinding.keys()
          ),
        }
      }
    })
  }

  /// Unregisters all hotkeys and stops listening for them.
  pub(crate) fn terminate(&mut self) -> crate::Result<()> {
    let Some(id) = self.callback_id.take() else {
      return Ok(());
    };

    self.update(&[])?;
    self.dispatcher.deregister_wndproc_callback(id)
  }
}

impl std::fmt::Debug for HotkeyListener {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("HotkeyListener")
      .field("registered", &self.registered)
      .finish_non_exhaustive()
  }
}

impl Drop for HotkeyListener {
  fn drop(&mut self) {
    if let Err(err) = self.terminate() {
      tracing::warn!("Failed to terminate hotkey listener: {err}");
    }
  }
}

#[cfg(test)]
mod tests {
  use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_SHIFT, VK_ESCAPE, VK_J,
  };

  use super::Hotkey;
  use crate::{Key, Keybinding};

  fn hotkey(keys: &[Key]) -> Option<Hotkey> {
    let keybinding = Keybinding::new(keys.to_vec()).expect("Has keys.");
    Hotkey::from_keybinding(&keybinding)
  }

  #[test]
  fn converts_keybindings_with_generic_modifiers() {
    assert_eq!(
      hotkey(&[Key::Alt, Key::Shift, Key::J])
        .map(|hotkey| (u32::from(hotkey.modifiers), hotkey.vk_code)),
      Some(((MOD_ALT | MOD_SHIFT).0, VK_J.0))
    );

    // Binding modes can bind a key on its own.
    assert_eq!(
      hotkey(&[Key::Escape])
        .map(|hotkey| (hotkey.modifiers, hotkey.vk_code)),
      Some((0, VK_ESCAPE.0))
    );
  }

  #[test]
  fn skips_keybindings_a_hotkey_cannot_express() {
    // As a hotkey, this would also fire for the right Alt key.
    assert_eq!(hotkey(&[Key::LAlt, Key::J]), None);
    assert_eq!(hotkey(&[Key::A, Key::J]), None);
  }

  #[test]
  fn reads_the_pressed_hotkey_from_its_message() {
    // Alt+J, as Windows sends it.
    assert_eq!(
      Hotkey::from_message(0x004A_0001),
      hotkey(&[Key::Alt, Key::J])
    );
  }
}
