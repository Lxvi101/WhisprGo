//! Text around the cursor that Pro Mode may send as reference context.
//! Captured with UI Automation by `whisprgo-input`; consumed by the Instruct
//! Pro prompt and Gemini vocabulary hints in `whisprgo-cloud`.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextSnapshot {
    /// Friendly application name, such as "Microsoft Word".
    pub application_name: String,
    /// Executable file name, such as "WINWORD.EXE" (the Mac bundle identifier's counterpart).
    pub executable: Option<String>,
    pub window_title: Option<String>,
    /// Browser address or document path, when UI Automation exposes one.
    pub document_url: Option<String>,
    /// UI Automation control type of the focused element, such as "Edit" or "Document".
    pub focused_role: Option<String>,
    pub text_before_cursor: String,
    pub selected_text: String,
    pub text_after_cursor: String,
    pub nearby_text: String,
}

impl ContextSnapshot {
    pub const BEFORE_CHARACTER_LIMIT: usize = 1_600;
    pub const SELECTED_CHARACTER_LIMIT: usize = 800;
    pub const AFTER_CHARACTER_LIMIT: usize = 1_600;
    pub const NEARBY_CHARACTER_LIMIT: usize = 2_800;

    pub fn focused_text_character_count(&self) -> usize {
        self.text_before_cursor.chars().count()
            + self.selected_text.chars().count()
            + self.text_after_cursor.chars().count()
    }

    pub fn text_character_count(&self) -> usize {
        self.focused_text_character_count() + self.nearby_text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.application_name.is_empty()
            && self.window_title.is_none()
            && self.document_url.is_none()
            && self.text_before_cursor.is_empty()
            && self.selected_text.is_empty()
            && self.text_after_cursor.is_empty()
            && self.nearby_text.is_empty()
    }
}
