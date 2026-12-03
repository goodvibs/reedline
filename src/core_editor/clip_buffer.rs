use crate::Granularity;

/// Defines an interface to interact with a Clipboard for cut and paste.
///
/// Mutable reference requirements are stricter than always necessary, but the currently used system clipboard API demands them for exclusive access.
pub trait Clipboard: Send {
    fn set(&mut self, content: &str, mode: Granularity);

    fn get(&mut self) -> (String, Granularity);

    /// Store one clipboard entry per cursor (Helix-style multi-cursor register).
    ///
    /// Defaults to joining entries with `"\n"` and forwarding to [`set`](Self::set).
    fn set_entries(&mut self, entries: Vec<String>, mode: Granularity) {
        self.set(&entries.join("\n"), mode);
    }

    /// Retrieve per-cursor clipboard entries along with their granularity.
    ///
    /// Defaults to wrapping [`get`](Self::get) as a single entry.
    fn get_entries(&mut self) -> (Vec<String>, Granularity) {
        let (content, mode) = self.get();
        (vec![content], mode)
    }

    #[allow(dead_code)]
    fn clear(&mut self) {
        self.set("", Granularity::CharWise);
    }

    #[allow(dead_code)]
    fn len(&mut self) -> usize {
        self.get().0.len()
    }
}

/// Simple buffer that provides a clipboard only usable within the application/library.
#[derive(Default)]
pub struct LocalClipboard {
    entries: Vec<String>,
    mode: Granularity,
}

impl LocalClipboard {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Clipboard for LocalClipboard {
    fn set(&mut self, content: &str, mode: Granularity) {
        self.entries = vec![content.to_owned()];
        self.mode = mode;
    }

    fn get(&mut self) -> (String, Granularity) {
        (self.entries.join("\n"), self.mode)
    }

    fn set_entries(&mut self, entries: Vec<String>, mode: Granularity) {
        self.entries = entries;
        self.mode = mode;
    }

    fn get_entries(&mut self) -> (Vec<String>, Granularity) {
        (self.entries.clone(), self.mode)
    }
}

/// Creates a local clipboard
pub fn get_local_clipboard() -> Box<dyn Clipboard> {
    Box::new(LocalClipboard::new())
}

#[cfg(feature = "system_clipboard")]
pub use system_clipboard::SystemClipboard;

/// Creates a handle for the OS clipboard
#[cfg(feature = "system_clipboard")]
pub fn get_system_clipboard() -> Box<dyn Clipboard> {
    SystemClipboard::new().map_or_else(
        |_e| Box::new(LocalClipboard::new()) as Box<dyn Clipboard>,
        |cb| Box::new(cb),
    )
}

#[cfg(feature = "system_clipboard")]
mod system_clipboard {
    use super::*;
    use arboard::Clipboard as Arboard;

    /// Wrapper around [`arboard`](https://docs.rs/arboard) crate
    ///
    /// Requires that the feature `system_clipboard` is enabled
    pub struct SystemClipboard {
        cb: Arboard,
        local_copy: String,
        local_entries: Vec<String>,
        mode: Granularity,
    }

    impl SystemClipboard {
        pub fn new() -> Result<Self, arboard::Error> {
            Ok(SystemClipboard {
                cb: Arboard::new()?,
                local_copy: String::new(),
                local_entries: Vec::new(),
                mode: Granularity::CharWise,
            })
        }
    }

    impl Clipboard for SystemClipboard {
        fn set(&mut self, content: &str, mode: Granularity) {
            self.local_copy = content.to_owned();
            self.local_entries = vec![content.to_owned()];
            let _ = self.cb.set_text(content);
            self.mode = mode;
        }

        fn get(&mut self) -> (String, Granularity) {
            let system_content = self.cb.get_text().unwrap_or_default();
            if system_content == self.local_copy {
                // We assume the content was yanked inside the line editor and the last yank determined the mode.
                (system_content, self.mode)
            } else {
                // Content has changed, default to direct insertion.
                (system_content, Granularity::CharWise)
            }
        }

        fn set_entries(&mut self, entries: Vec<String>, mode: Granularity) {
            self.local_copy = entries.join("\n");
            self.local_entries = entries;
            let _ = self.cb.set_text(&self.local_copy);
            self.mode = mode;
        }

        fn get_entries(&mut self) -> (Vec<String>, Granularity) {
            let system_content = self.cb.get_text().unwrap_or_default();
            if system_content == self.local_copy {
                (self.local_entries.clone(), self.mode)
            } else {
                (vec![system_content], Granularity::CharWise)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "system_clipboard")]
    use super::get_system_clipboard;
    use super::{get_local_clipboard, Clipboard};
    use crate::Granularity;

    #[test]
    fn reads_back_local() {
        let mut cb = get_local_clipboard();
        // If the system clipboard is used we want to persist it for the user
        let previous_state = cb.get().0;

        // Actual test
        cb.set("test", Granularity::CharWise);
        assert_eq!(cb.len(), 4);
        assert_eq!(cb.get().0, "test".to_owned());
        cb.clear();
        assert_eq!(cb.get().0, String::new());

        // Restore!

        cb.set(&previous_state, Granularity::CharWise);
    }

    #[test]
    fn local_clipboard_multi_entries() {
        let mut cb = get_local_clipboard();

        // Empty default returns empty entries and empty joined string.
        assert_eq!(
            cb.get_entries(),
            (Vec::<String>::new(), Granularity::CharWise)
        );
        assert_eq!(cb.get(), (String::new(), Granularity::CharWise));

        // Single set() is visible as a 1-element entry list.
        cb.set("solo", Granularity::LineWise);
        assert_eq!(
            cb.get_entries(),
            (vec!["solo".to_owned()], Granularity::LineWise)
        );
        assert_eq!(cb.get(), ("solo".to_owned(), Granularity::LineWise));

        // Multi-entry set_entries() preserves individual entries and joins with "\n" for get().
        cb.set_entries(
            vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()],
            Granularity::CharWise,
        );
        assert_eq!(
            cb.get_entries(),
            (
                vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()],
                Granularity::CharWise
            )
        );
        assert_eq!(
            cb.get(),
            ("alpha\nbeta\ngamma".to_owned(), Granularity::CharWise)
        );
    }

    #[test]
    fn default_clipboard_trait_entries_fallback() {
        struct MinimalClipboard {
            content: String,
            mode: Granularity,
        }
        impl Clipboard for MinimalClipboard {
            fn set(&mut self, content: &str, mode: Granularity) {
                self.content = content.to_owned();
                self.mode = mode;
            }
            fn get(&mut self) -> (String, Granularity) {
                (self.content.clone(), self.mode)
            }
        }

        let mut cb = MinimalClipboard {
            content: String::new(),
            mode: Granularity::CharWise,
        };
        cb.set_entries(
            vec!["one".to_owned(), "two".to_owned()],
            Granularity::LineWise,
        );
        assert_eq!(cb.get(), ("one\ntwo".to_owned(), Granularity::LineWise));
        assert_eq!(
            cb.get_entries(),
            (vec!["one\ntwo".to_owned()], Granularity::LineWise)
        );
    }

    #[cfg(feature = "system_clipboard")]
    #[test]
    fn reads_back_system() {
        let mut cb = get_system_clipboard();
        // If the system clipboard is used we want to persist it for the user
        let previous_state = cb.get().0;

        // Actual test
        cb.set("test", Granularity::CharWise);
        assert_eq!(cb.len(), 4);
        assert_eq!(cb.get().0, "test".to_owned());
        cb.clear();
        assert_eq!(cb.get().0, String::new());

        // Restore!

        cb.set(&previous_state, Granularity::CharWise);
    }
}
