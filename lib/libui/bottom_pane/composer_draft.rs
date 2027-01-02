use std::path::PathBuf;

use chaos_ipc::user_input::TextElement;

use crate::bottom_pane::ChatComposer;

#[derive(Default, Clone, PartialEq)]
pub(super) struct ComposerDraft {
    pub(super) text: String,
    pub(super) text_elements: Vec<TextElement>,
    pub(super) local_image_paths: Vec<PathBuf>,
    pub(super) pending_pastes: Vec<(String, String)>,
}

fn local_image_paths(composer: &ChatComposer) -> Vec<PathBuf> {
    composer
        .local_images()
        .into_iter()
        .map(|img| img.path)
        .collect()
}

impl ComposerDraft {
    pub(super) fn capture(composer: &ChatComposer) -> Self {
        Self {
            text: composer.current_text(),
            text_elements: composer.text_elements(),
            local_image_paths: local_image_paths(composer),
            pending_pastes: composer.pending_pastes(),
        }
    }

    pub(super) fn submitted(
        composer: &ChatComposer,
        text: String,
        text_elements: Vec<TextElement>,
    ) -> Self {
        Self {
            text,
            text_elements,
            local_image_paths: local_image_paths(composer),
            pending_pastes: Vec::new(),
        }
    }

    pub(super) fn restore_into(self, composer: &mut ChatComposer) {
        composer.set_text_content(self.text, self.text_elements, self.local_image_paths);
        composer.set_pending_pastes(self.pending_pastes);
    }

    pub(super) fn text_with_pending(&self) -> String {
        if self.pending_pastes.is_empty() {
            return self.text.clone();
        }
        debug_assert!(
            !self.text_elements.is_empty(),
            "pending pastes should always have matching text elements"
        );
        let (expanded, _) = ChatComposer::expand_pending_pastes(
            &self.text,
            self.text_elements.clone(),
            &self.pending_pastes,
        );
        expanded
    }
}
