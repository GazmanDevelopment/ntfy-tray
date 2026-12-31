//! "Start with Windows": one value in the current user's Run key. No admin rights, nothing outside that one value.

use anyhow::{Result, bail};
use std::path::Path;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "NtfyTray";

pub struct Autostart {
    key_path: String,
    value_name: String,
}

impl Autostart {
    /// The real Run key.
    pub fn new() -> Self {
        Self { key_path: RUN_KEY.into(), value_name: VALUE_NAME.into() }
    }

    /// Somewhere else, so tests never touch the real startup list.
    #[cfg(test)]
    fn at(key_path: &str) -> Self {
        Self { key_path: key_path.into(), value_name: VALUE_NAME.into() }
    }

    /// Only the released program may add itself to startup. A debug build, or one run against a test profile
    /// (`NTFY_TRAY_HOME`), must never leave an entry pointing into a build folder.
    pub fn allowed() -> bool {
        !cfg!(debug_assertions) && std::env::var_os("NTFY_TRAY_HOME").is_none()
    }

    /// What Windows runs at sign-in: the program, hidden in the tray.
    pub fn command_for(exe: &Path) -> Result<String> {
        let text = exe.to_string_lossy();
        if text.contains('"') {
            bail!("the program path contains a quote mark, so it cannot be used as a startup entry");
        }
        Ok(format!("\"{text}\" --minimized"))
    }

    /// Is there a startup entry at all?
    pub fn is_enabled(&self) -> bool {
        self.current().is_some()
    }

    /// Is the entry pointing at this copy of the program? False after the program has been moved.
    pub fn points_to(&self, exe: &Path) -> bool {
        match (self.current(), Self::command_for(exe)) {
            (Some(now), Ok(want)) => now.eq_ignore_ascii_case(&want),
            _ => false,
        }
    }

    pub fn set_enabled(&self, on: bool, exe: &Path) -> Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if on {
            let command = Self::command_for(exe)?;
            let (key, _) = hkcu.create_subkey(&self.key_path)?;
            key.set_value(&self.value_name, &command)?;
        } else if let Ok(key) = hkcu.open_subkey_with_flags(&self.key_path, KEY_SET_VALUE) {
            match key.delete_value(&self.value_name) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn current(&self) -> Option<String> {
        let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(&self.key_path, KEY_READ).ok()?;
        key.get_value::<String, _>(&self.value_name).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch key that is removed afterwards.
    struct Scratch(String);
    impl Scratch {
        fn new() -> Self {
            Self(format!(r"Software\NtfyTrayTest\{}", uuid::Uuid::new_v4().simple()))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(&self.0);
        }
    }

    #[test]
    fn the_command_runs_the_program_hidden_and_quotes_the_path() {
        let c = Autostart::command_for(Path::new(r"C:\Program Files\ntfy-tray\ntfy-tray.exe")).unwrap();
        assert_eq!(c, r#""C:\Program Files\ntfy-tray\ntfy-tray.exe" --minimized"#);
        assert!(Autostart::command_for(Path::new("C:\\a\"b\\x.exe")).is_err());
    }

    #[test]
    fn it_can_be_switched_on_and_off_and_off_again() {
        let scratch = Scratch::new();
        let a = Autostart::at(&scratch.0);
        let exe = Path::new(r"C:\Tools\ntfy-tray.exe");
        assert!(!a.is_enabled());
        a.set_enabled(false, exe).unwrap(); // nothing there: fine
        a.set_enabled(true, exe).unwrap();
        assert!(a.is_enabled() && a.points_to(exe));
        assert!(!a.points_to(Path::new(r"C:\Elsewhere\ntfy-tray.exe")));
        a.set_enabled(true, exe).unwrap(); // twice: fine
        a.set_enabled(false, exe).unwrap();
        assert!(!a.is_enabled());
        a.set_enabled(false, exe).unwrap();
    }
}
