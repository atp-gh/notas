//! Application actions and their key bindings.

use gpui_kit::{App, KeyBinding, actions};

actions!(
    notas,
    [
        SetSourceMode,
        SetSplitMode,
        SetPreviewMode,
        SaveNote,
        NewNote,
        NewFolder,
        QuickOpen,
        FullTextSearch,
        ToggleSidebar,
        OpenSettings,
        RenameNote,
        SyncNow,
        ZoomIn,
        ZoomOut,
        ZoomReset,
    ]
);

/// Key context name carried by the root view.
pub const APP_CONTEXT: &str = "Notas";

/// Register global application key bindings. Editor-local bindings (undo, find, selection)
/// remain untouched because they sit in more specific focus contexts.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-1", SetSourceMode, None),
        KeyBinding::new("ctrl-2", SetSplitMode, None),
        KeyBinding::new("ctrl-3", SetPreviewMode, None),
        KeyBinding::new("ctrl-s", SaveNote, None),
        KeyBinding::new("ctrl-n", NewNote, None),
        KeyBinding::new("ctrl-shift-n", NewFolder, None),
        KeyBinding::new("ctrl-p", QuickOpen, None),
        KeyBinding::new("ctrl-shift-f", FullTextSearch, None),
        KeyBinding::new("ctrl-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("f2", RenameNote, None),
        KeyBinding::new("ctrl--", ZoomOut, None),
        KeyBinding::new("ctrl-=", ZoomIn, None),
        KeyBinding::new("ctrl-+", ZoomIn, None),
        KeyBinding::new("ctrl-add", ZoomIn, None),
        KeyBinding::new("ctrl-subtract", ZoomOut, None),
        KeyBinding::new("ctrl-0", ZoomReset, None),
    ]);
}
