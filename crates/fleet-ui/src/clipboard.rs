//! The system clipboard, or a stand-in for tests.

pub(crate) enum Clipboard {
    System(arboard::Clipboard),
    Unavailable,
    #[cfg(test)]
    Fake {
        text: String,
        primary: String,
    },
}

impl Clipboard {
    pub(crate) fn system() -> Self {
        arboard::Clipboard::new().map_or(Self::Unavailable, Self::System)
    }

    pub(crate) fn get(&mut self) -> Result<String, String> {
        match self {
            Self::System(cb) => cb.get_text().map_err(|e| format!("Paste failed: {e}")),
            Self::Unavailable => Err("Clipboard unavailable".to_string()),
            #[cfg(test)]
            Self::Fake { text, .. } => Ok(text.clone()),
        }
    }

    /// The text that is currently selected somewhere (X11 and Wayland only).
    pub(crate) fn get_primary(&mut self) -> Option<String> {
        match self {
            #[cfg(target_os = "linux")]
            Self::System(cb) => {
                use arboard::{GetExtLinux, LinuxClipboardKind};
                let text = cb.get().clipboard(LinuxClipboardKind::Primary).text();
                text.ok().filter(|t| !t.is_empty())
            }
            #[cfg(test)]
            Self::Fake { primary, .. } => Some(primary.clone()).filter(|t| !t.is_empty()),
            _ => None,
        }
    }

    pub(crate) fn set(&mut self, new: String) -> Result<(), String> {
        match self {
            Self::System(cb) => cb.set_text(new).map_err(|e| format!("Copy failed: {e}")),
            Self::Unavailable => Err("Clipboard unavailable".to_string()),
            #[cfg(test)]
            Self::Fake { text, .. } => {
                *text = new;
                Ok(())
            }
        }
    }

    pub(crate) fn set_primary(&mut self, new: String) {
        match self {
            #[cfg(target_os = "linux")]
            Self::System(cb) => {
                use arboard::{LinuxClipboardKind, SetExtLinux};
                let _ = cb.set().clipboard(LinuxClipboardKind::Primary).text(new);
            }
            #[cfg(test)]
            Self::Fake { primary, .. } => *primary = new,
            _ => drop(new),
        }
    }
}
