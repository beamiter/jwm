//! File clipboard entries retain the selected backend and native file names.

use crate::remote_download_ui::DownloadSource;
use gtk4::{gdk, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

struct Published {
    content: gdk::ContentProvider,
    sources: Rc<[DownloadSource]>,
}

thread_local! {
    static PUBLISHED: RefCell<Option<Published>> = const { RefCell::new(None) };
}

pub(super) fn publish(
    clipboard: &gdk::Clipboard,
    sources: Vec<DownloadSource>,
) -> Result<(), &'static str> {
    let addresses: Vec<_> = sources
        .iter()
        .map(|(location, _, _)| location.uri())
        .collect();
    let uri_list = addresses.join("\r\n") + "\r\n";
    let content = gdk::ContentProvider::new_union(&[
        gdk::ContentProvider::for_bytes("text/uri-list", &glib::Bytes::from_owned(uri_list)),
        gdk::ContentProvider::for_value(&addresses.join("\n").to_value()),
    ]);
    clipboard
        .set_content(Some(&content))
        .map_err(|_| "无法设置系统文件剪贴板。")?;
    PUBLISHED.with_borrow_mut(|published| {
        *published = Some(Published {
            content,
            sources: sources.into(),
        });
    });
    Ok(())
}

pub(super) fn sources(clipboard: &gdk::Clipboard) -> Option<Rc<[DownloadSource]>> {
    PUBLISHED.with_borrow(|published| {
        let published = published.as_ref()?;
        // Only a JWM selection can authorize the backend and destination name.
        (clipboard.is_local() && clipboard.content().as_ref() == Some(&published.content))
            .then(|| published.sources.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_location::RemoteLocation;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    #[test]
    #[ignore = "requires a private X11 or Wayland display"]
    fn remote_sources_require_the_exact_clipboard_offer() {
        gtk4::init().unwrap();
        let clipboard = gdk::Display::default().unwrap().clipboard();
        let parent = RemoteLocation::parse("docker://staging@workbench/workspace")
            .unwrap()
            .unwrap();
        let name = OsString::from_vec(b"raw-%\xff\n".to_vec());
        let location = parent.child(&name).unwrap();
        let selection = vec![(location.clone(), name, Some(80))];
        publish(&clipboard, selection.clone()).unwrap();
        assert_eq!(sources(&clipboard).as_deref(), Some(selection.as_slice()));
        assert!(clipboard.formats().contain_mime_type("text/uri-list"));
        let address = glib::MainContext::default()
            .block_on(clipboard.read_text_future())
            .unwrap()
            .unwrap();
        assert_eq!(address.as_str(), location.uri());

        let same_uri = glib::Bytes::from_owned(location.uri() + "\r\n");
        clipboard
            .set_content(Some(&gdk::ContentProvider::for_bytes(
                "text/uri-list",
                &same_uri,
            )))
            .unwrap();
        assert!(sources(&clipboard).is_none());
    }
}
