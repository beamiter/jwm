use gtk4::{gio, glib, prelude::*};
use jwm_file_core::Cancellation;

/// Witness the native route on both sides of the asynchronous MIME query. A
/// caller still checks its UI scope immediately before handing off the URI.
pub(super) async fn check(
    file: &gio::File,
    cancel: &Cancellation,
    validate: impl FnOnce(&Cancellation) -> bool + Clone + Send + 'static,
) -> Option<Result<gio::FileInfo, glib::Error>> {
    async fn verify(
        cancel: Cancellation,
        validate: impl FnOnce(&Cancellation) -> bool + Send + 'static,
    ) -> bool {
        matches!(
            gio::spawn_blocking(move || validate(&cancel)).await,
            Ok(true)
        )
    }

    if !verify(cancel.clone(), validate.clone()).await {
        return None;
    }
    let info = file
        .query_info_future(
            "standard::type,standard::content-type,access::can-execute",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
        )
        .await;
    verify(cancel.clone(), validate).await.then_some(info)
}
