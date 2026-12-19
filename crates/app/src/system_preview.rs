//! App-side [`diffbrew_preview_ui::PreviewHost`] adapter for system preview.

pub(crate) use diffbrew_preview_ui::system_preview::*;

pub(crate) struct AppPreviewHost(pub(crate) gpui_kit::WeakEntity<crate::Diffbrew>);

impl diffbrew_preview_ui::PreviewHost for AppPreviewHost {
    fn preferences_writer(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<diffbrew_ui::operations::SerialExecutor> {
        self.0
            .upgrade()
            .map(|app| app.read(cx).preferences_writer.clone())
    }

    #[cfg(target_os = "linux")]
    fn active_window_identifier(
        &self,
    ) -> futures::future::BoxFuture<'static, Option<ashpd::WindowIdentifier>> {
        gpui_linux::active_window_identifier()
    }
}

pub(crate) fn opener(owner: gpui_kit::WeakEntity<crate::Diffbrew>, showing: Showing) -> Opener {
    Opener::new(std::rc::Rc::new(AppPreviewHost(owner)), showing)
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) use diffbrew_preview_ui::system_preview::test_support::*;
}
