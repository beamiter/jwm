//! Standalone HTML with verified source assets embedded inside an opaque frame.

use super::{
    DocumentFormat, PreviewCancel, Resources, Source, asset_base, asset_path, content_type, prepare,
};
use crate::knowledge_ui::source_browser::preview::canvas;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Component, Path, PathBuf},
};

const VIRTUAL_BASE: &str = "https://jwm-offline.invalid/";
const MAX_ASSETS: usize = 48;
const MAX_TOTAL: usize = 64 * 1024 * 1024;
const MAX_DOCUMENT: usize = 128 * 1024 * 1024;
const POLICY: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval' data: blob:; style-src 'unsafe-inline' data: blob:; img-src data: blob:; font-src data:; media-src data: blob:; connect-src data: blob:; object-src 'none'; frame-src 'none'; base-uri https://jwm-offline.invalid; form-action 'none'";

pub(super) fn present(source: Source, parent: &gtk::Window) {
    choose(source, None, parent);
}

pub(super) fn present_text(source: Source, text: String, parent: &gtk::Window) {
    choose(source, Some(text), parent);
}

fn choose(source: Source, text: Option<String>, parent: &gtk::Window) {
    let dialog = gtk::FileChooserNative::builder()
        .title("导出独立 HTML")
        .action(gtk::FileChooserAction::Save)
        .accept_label("导出")
        .cancel_label("取消")
        .modal(true)
        .transient_for(parent)
        .build();
    dialog.set_current_name("knowledge-report.html");
    let parent = parent.downgrade();
    crate::knowledge_ui::present_export(&dialog, move |target| async move {
        let result = match document(source, text).await {
            Ok(html) => target
                .replace_contents_future(
                    html.into_bytes(),
                    None,
                    false,
                    gio::FileCreateFlags::REPLACE_DESTINATION,
                )
                .await
                .map(|_| ())
                .map_err(|(_, error)| error.to_string()),
            Err(error) => Err(error),
        };
        if let Some(parent) = parent.upgrade().filter(|window| window.is_mapped()) {
            let message = match result {
                Ok(()) => "已导出独立 HTML，可离线打开。".into(),
                Err(error) => format!("HTML 导出失败。{error}"),
            };
            let dialog = gtk::MessageDialog::builder()
                .transient_for(&parent)
                .modal(true)
                .text(&message)
                .buttons(gtk::ButtonsType::Close)
                .build();
            dialog.connect_response(|dialog, _| dialog.destroy());
            dialog.present();
        }
    });
}

pub(super) async fn document(source: Source, draft: Option<String>) -> Result<String, String> {
    let html = match source.format {
        DocumentFormat::Html => true,
        DocumentFormat::Canvas => false,
        DocumentFormat::Markdown => return Err("独立 HTML 导出支持 HTML 与 Canvas 报告。".into()),
    };
    let prepared = prepare(source, PreviewCancel::default()).await?;
    let source = draft.unwrap_or(prepared.original);
    let limit = if html {
        super::REPORT_BYTES
    } else {
        canvas::MAX_SOURCE_BYTES
    };
    if source.len() > limit {
        return Err("内容超过 HTML 导出大小上限。".into());
    }
    let folder = prepared
        .relative
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let resources = Resources::new(prepared.assets);
    let assets = collect(&source, &folder, &resources).await?;
    let inner = if html {
        source
    } else {
        let filename = prepared
            .relative
            .file_name()
            .unwrap_or(prepared.relative.as_os_str())
            .to_string_lossy();
        let full = canvas::document(&source, &filename)?;
        extract_frame(&full).ok_or("无法创建 Canvas 离线文档。")?
    };
    bundle(&inner, &folder, assets)
}

#[derive(Clone)]
struct Asset {
    bytes: Vec<u8>,
    mime: String,
}

async fn collect(
    source: &str,
    folder: &Path,
    resources: &Resources,
) -> Result<BTreeMap<PathBuf, Asset>, String> {
    let mut required = BTreeSet::new();
    for reference in required_references(source) {
        if reference.starts_with("data:") || reference.starts_with('#') {
            continue;
        }
        let path = resolve(folder, &reference)
            .ok_or_else(|| format!("资源 {reference} 无法打包，导出需要来源内的相对资源。"))?;
        required.insert(path);
    }
    let mut pending: VecDeque<_> = references(source)
        .into_iter()
        .filter_map(|reference| resolve(folder, &reference))
        .collect();
    pending.extend(required.iter().cloned());
    let mut attempted = BTreeSet::new();
    let mut assets = BTreeMap::new();
    let mut total = 0;
    while let Some(path) = pending.pop_front() {
        if !attempted.insert(path.clone()) {
            continue;
        }
        if attempted.len() > MAX_ASSETS {
            return Err("报告引用的资源超过 48 个导出上限。".into());
        }
        let uri = format!("{}{}", super::ASSET_BASE, encoded(&path));
        let asset = resources.obtain(&uri);
        let read = match asset {
            Some(asset) => asset.read().await,
            None => None,
        };
        let Some((bytes, mime)) = read else {
            if required.contains(&path) {
                return Err(format!(
                    "无法打包引用的资源 {}。请确认文件存在且属于当前来源。",
                    path.to_string_lossy()
                ));
            }
            continue;
        };
        total += bytes.len();
        if total > MAX_TOTAL {
            return Err("报告资源总计超过 64 MiB 导出上限。".into());
        }
        let mime = mime.to_str().map_err(|_| "资源格式无效。")?.to_owned();
        if text_type(&mime) {
            let text =
                std::str::from_utf8(&bytes).map_err(|_| "脚本、样式或数据文件需要 UTF-8 编码。")?;
            let folder = path.parent().unwrap_or_else(|| Path::new(""));
            pending.extend(
                references(text)
                    .into_iter()
                    .filter_map(|reference| resolve(folder, &reference)),
            );
        }
        assets.insert(path, Asset { bytes, mime });
    }
    Ok(assets)
}

fn required_references(source: &str) -> Vec<String> {
    let mut result = Vec::new();
    let lower = source.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(start) = lower[offset..].find('<') {
        let start = start + offset;
        let Some(end) = tag_end(source, start) else {
            break;
        };
        let tag = &source[start..=end];
        let tag_lower = &lower[start..=end];
        if ["<script", "<img", "<link", "<source", "<audio", "<video"]
            .iter()
            .any(|prefix| tag_lower.starts_with(prefix))
        {
            for (name, _, _, reference) in attributes(tag) {
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "src" | "href" | "poster"
                ) {
                    result.push(reference);
                }
            }
        }
        offset = end + 1;
        if tag_lower.starts_with("<script")
            && let Some(end) = lower[offset..].find("</script")
        {
            offset += end;
        }
    }
    result
}

fn text_type(mime: &str) -> bool {
    matches!(
        mime,
        "text/javascript"
            | "text/css"
            | "application/json"
            | "text/csv"
            | "text/tab-separated-values"
            | "image/svg+xml"
    )
}

fn resolve(folder: &Path, reference: &str) -> Option<PathBuf> {
    let reference = reference.trim();
    if reference.is_empty()
        || reference.starts_with(['#', '/'])
        || reference.contains(['\\', ':', '\0'])
    {
        return None;
    }
    let reference = reference.split(['?', '#']).next()?;
    let decoded = glib::Uri::unescape_bytes(reference, Some("\\")).ok()?;
    use std::os::unix::ffi::OsStrExt;
    let reference = Path::new(std::ffi::OsStr::from_bytes(&decoded));
    let mut result = folder.to_path_buf();
    for component in reference.components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => {
                if !result.pop() {
                    return None;
                }
            }
            Component::Normal(name)
                if !name.as_bytes().starts_with(b".") && !name.as_bytes().contains(&0) =>
            {
                result.push(name)
            }
            _ => return None,
        }
    }
    content_type(&result)?;
    let uri = format!("{}{}", super::ASSET_BASE, encoded(&result));
    asset_path(&uri)
}

fn encoded(path: &Path) -> String {
    asset_base(path)
        .trim_start_matches(super::ASSET_BASE)
        .trim_end_matches('/')
        .to_owned()
}

// Quoted source literals include HTML attributes, JavaScript fetch/image paths,
// stylesheet imports and JSON data references. Unquoted CSS url() is included.
fn references(source: &str) -> Vec<String> {
    let mut values = quoted(source)
        .into_iter()
        .map(|(_, _, value)| value)
        .collect::<Vec<_>>();
    let mut offset = 0;
    while let Some(start) = source[offset..].find("url(") {
        let start = offset + start + 4;
        let Some(end) = source[start..].find(')') else {
            break;
        };
        values.push(
            source[start..start + end]
                .trim()
                .trim_matches(['\'', '"'])
                .to_owned(),
        );
        offset = start + end + 1;
    }
    values
}

fn quoted(source: &str) -> Vec<(usize, usize, String)> {
    let bytes = source.as_bytes();
    let mut result = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let quote = bytes[index];
        if quote != b'\'' && quote != b'"' && quote != b'`' {
            index += 1;
            continue;
        }
        let start = index + 1;
        index = start;
        let mut escaped = false;
        while index < bytes.len() {
            if bytes[index] == quote && !escaped {
                break;
            }
            escaped = bytes[index] == b'\\' && !escaped;
            if bytes[index] != b'\\' {
                escaped = false;
            }
            index += 1;
        }
        if index < bytes.len() && index - start <= 4096 {
            let value = &source[start..index];
            if !value.contains(['\n', '\r', '\\', '<', '>', '{', '}']) {
                result.push((start, index, value.to_owned()));
            }
        }
        index += 1;
    }
    result
}

fn bundle(inner: &str, folder: &Path, assets: BTreeMap<PathBuf, Asset>) -> Result<String, String> {
    let mut urls = BTreeMap::new();
    for (path, asset) in &assets {
        let data = render_asset(path, &assets, &mut BTreeSet::new())?;
        urls.insert(
            format!("{VIRTUAL_BASE}{}", encoded(path)),
            format!("data:{};base64,{}", asset.mime, base64(&data)),
        );
        if urls.values().map(String::len).sum::<usize>() > MAX_DOCUMENT / 2 {
            return Err("导出的内嵌资源超过单文件大小上限。".into());
        }
    }
    let source = remove_policy_and_base(inner);
    let source = rewrite_html(&source, folder, &urls);
    let json = serde_json::to_string(&urls)
        .map_err(|error| error.to_string())?
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    let base = format!("{VIRTUAL_BASE}{}", encoded(folder));
    let base = if base.ends_with('/') {
        base
    } else {
        format!("{base}/")
    };
    let boot = OFFLINE_BOOT.replace("__ASSET_MAP__", &json).replace(
        "__BASE__",
        &serde_json::to_string(&base).map_err(|error| error.to_string())?,
    );
    let inner = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{POLICY}\"><base href=\"{base}\"><script>{boot}</script>{source}"
    );
    let inner = attribute(&inner);
    if inner.len() > MAX_DOCUMENT {
        return Err("导出的 HTML 超过 128 MiB 单文件上限。".into());
    }
    Ok(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><style>html,body,iframe{{margin:0;width:100%;height:100%;border:0;display:block}}</style></head><body><iframe title=\"离线知识报告\" sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\" srcdoc=\"{inner}\"></iframe></body></html>"
    ))
}

fn rewrite_css(
    source: &str,
    folder: &Path,
    assets: &BTreeMap<PathBuf, Asset>,
    visiting: &mut BTreeSet<PathBuf>,
) -> Result<String, String> {
    let mut result = source.to_owned();
    for reference in references(source) {
        let Some(path) = resolve(folder, &reference) else {
            continue;
        };
        let Some(asset) = assets.get(&path) else {
            continue;
        };
        let bytes = render_asset(&path, assets, visiting)?;
        let url = format!("data:{};base64,{}", asset.mime, base64(&bytes));
        result = result.replace(&format!("url({reference})"), &format!("url(\"{url}\")"));
        result = result.replace(&format!("'{reference}'"), &format!("'{url}'"));
        result = result.replace(&format!("\"{reference}\""), &format!("\"{url}\""));
        if result.len() > MAX_DOCUMENT / 2 {
            return Err("内嵌样式资源超过单文件大小上限。".into());
        }
    }
    Ok(result)
}

fn render_asset(
    path: &Path,
    assets: &BTreeMap<PathBuf, Asset>,
    visiting: &mut BTreeSet<PathBuf>,
) -> Result<Vec<u8>, String> {
    let asset = assets.get(path).ok_or("引用的资源未被打包。")?;
    if !visiting.insert(path.to_path_buf()) {
        return Err("循环引用的脚本或样式无法导出为单个文件。".into());
    }
    let bytes = match asset.mime.as_str() {
        "text/css" => {
            let text = std::str::from_utf8(&asset.bytes).map_err(|_| "样式需要 UTF-8 编码。")?;
            rewrite_css(
                text,
                path.parent().unwrap_or_else(|| Path::new("")),
                assets,
                visiting,
            )?
            .into_bytes()
        }
        "text/javascript" => {
            let text = std::str::from_utf8(&asset.bytes).map_err(|_| "脚本需要 UTF-8 编码。")?;
            let mut result = text.to_owned();
            for (begin, end, reference) in quoted(text).into_iter().rev() {
                let before = text[..begin - 1].trim_end();
                if !(before.ends_with("from")
                    || before.ends_with("import")
                    || before.ends_with("import("))
                {
                    continue;
                }
                let Some(dependency) =
                    resolve(path.parent().unwrap_or_else(|| Path::new("")), &reference)
                else {
                    continue;
                };
                let Some(asset) = assets.get(&dependency) else {
                    return Err(format!("无法打包导入的脚本资源 {reference}。"));
                };
                let bytes = render_asset(&dependency, assets, visiting)?;
                result.replace_range(
                    begin..end,
                    &format!("data:{};base64,{}", asset.mime, base64(&bytes)),
                );
                if result.len() > MAX_DOCUMENT / 2 {
                    return Err("内嵌脚本资源超过单文件大小上限。".into());
                }
            }
            result.into_bytes()
        }
        _ => asset.bytes.clone(),
    };
    visiting.remove(path);
    Ok(bytes)
}

fn rewrite_html(source: &str, folder: &Path, urls: &BTreeMap<String, String>) -> String {
    let mut result = String::with_capacity(source.len());
    let mut offset = 0;
    let lower = source.to_ascii_lowercase();
    while let Some(start) = source[offset..].find('<') {
        let start = offset + start;
        result.push_str(&source[offset..start]);
        let Some(end) = tag_end(source, start) else {
            result.push_str(&source[start..]);
            return result;
        };
        let tag = &source[start..=end];
        let mut rewritten = tag.to_owned();
        for (name, begin, end, reference) in attributes(tag).into_iter().rev() {
            if name.eq_ignore_ascii_case("style") {
                rewritten.replace_range(begin..end, &rewrite_css_urls(&reference, folder, urls));
                continue;
            }
            let Some(path) = resolve(folder, &reference) else {
                continue;
            };
            if let Some(url) = urls.get(&format!("{VIRTUAL_BASE}{}", encoded(&path))) {
                rewritten.replace_range(begin..end, url);
            }
        }
        result.push_str(&rewritten);
        offset = end + 1;
        // Contents of scripts are untouched, as they can contain HTML strings.
        // Inline CSS is rebased using the same verified resource map.
        if lower[start..].starts_with("<script") && !lower[start..].starts_with("<scripture") {
            if let Some(close) = lower[offset..].find("</script") {
                result.push_str(&source[offset..offset + close]);
                offset += close;
            }
        } else if lower[start..].starts_with("<style")
            && let Some(close) = lower[offset..].find("</style")
        {
            result.push_str(&rewrite_css_urls(
                &source[offset..offset + close],
                folder,
                urls,
            ));
            offset += close;
        }
    }
    result.push_str(&source[offset..]);
    result
}

fn rewrite_css_urls(source: &str, folder: &Path, urls: &BTreeMap<String, String>) -> String {
    let mut result = source.to_owned();
    for reference in references(source) {
        let Some(path) = resolve(folder, &reference) else {
            continue;
        };
        let Some(url) = urls.get(&format!("{VIRTUAL_BASE}{}", encoded(&path))) else {
            continue;
        };
        result = result.replace(&format!("url({reference})"), &format!("url(\"{url}\")"));
        result = result.replace(&format!("'{reference}'"), &format!("'{url}'"));
        result = result.replace(&format!("\"{reference}\""), &format!("\"{url}\""));
    }
    result
}

fn tag_end(source: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in source.bytes().enumerate().skip(start + 1) {
        if let Some(active) = quote {
            if byte == active {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if byte == b'>' {
            return Some(index);
        }
    }
    None
}

fn attributes(tag: &str) -> Vec<(String, usize, usize, String)> {
    let bytes = tag.as_bytes();
    let mut index = 1;
    while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'>' {
        index += 1;
    }
    let mut result = Vec::new();
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || matches!(bytes[index], b'/' | b'>') {
            break;
        }
        let begin = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'>' | b'/')
        {
            index += 1;
        }
        let name = tag[begin..index].to_owned();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let quote = matches!(bytes[index], b'\'' | b'"').then_some(bytes[index]);
        if quote.is_some() {
            index += 1;
        }
        let begin = index;
        while index < bytes.len()
            && match quote {
                Some(quote) => bytes[index] != quote,
                None => !bytes[index].is_ascii_whitespace() && bytes[index] != b'>',
            }
        {
            index += 1;
        }
        result.push((name, begin, index, tag[begin..index].to_owned()));
        if quote.is_some() && index < bytes.len() {
            index += 1;
        }
    }
    result
}

fn remove_policy_and_base(source: &str) -> String {
    let lower = source.to_ascii_lowercase();
    let mut result = String::new();
    let mut offset = 0;
    while let Some(start) = lower[offset..].find('<') {
        let start = offset + start;
        result.push_str(&source[offset..start]);
        let Some(end) = tag_end(source, start) else {
            result.push_str(&source[start..]);
            return result;
        };
        let tag = &lower[start..=end];
        if !tag.starts_with("<base ")
            && tag != "<base>"
            && !(tag.starts_with("<meta ") && tag.contains("content-security-policy"))
        {
            result.push_str(&source[start..=end]);
        }
        offset = end + 1;
        if tag.starts_with("<script")
            && let Some(close) = lower[offset..].find("</script")
        {
            result.push_str(&source[offset..offset + close]);
            offset += close;
        }
    }
    result.push_str(&source[offset..]);
    result
}

fn extract_frame(source: &str) -> Option<String> {
    let begin = source.find("srcdoc=\"")? + 8;
    let end = source[begin..].find('"')? + begin;
    Some(
        source[begin..end]
            .replace("&quot;", "\"")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

fn attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        result.push(ALPHABET[((value >> 18) & 63) as usize] as char);
        result.push(ALPHABET[((value >> 12) & 63) as usize] as char);
        result.push(if chunk.len() > 1 {
            ALPHABET[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        result.push(if chunk.len() > 2 {
            ALPHABET[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    result
}

const OFFLINE_BOOT: &str = r#"(() => {
'use strict';
const assets = __ASSET_MAP__;
const base = __BASE__;
const originalFetch = window.fetch.bind(window);
const resolve = value => {
  const raw = typeof value === 'string' ? value : value && value.url;
  if (typeof raw !== 'string') return raw;
  if (/^(?:data:|blob:|#)/i.test(raw)) return raw;
  let key;
  try { key = new URL(raw.replace(/^jwm-report:\/\/assets\//, 'https://jwm-offline.invalid/'), base); key.hash=''; key.search=''; }
  catch { return null; }
  return Object.prototype.hasOwnProperty.call(assets, key.href) ? assets[key.href] : null;
};
window.fetch = (input, options) => {
  const target=resolve(input);
  return target ? originalFetch(target, options) : Promise.reject(new TypeError('Offline asset unavailable'));
};
const attribute = Element.prototype.setAttribute;
Element.prototype.setAttribute = function(name, value) {
  if (/^(?:src|href|poster|xlink:href)$/i.test(name)) {
    const resolved=resolve(value); if (resolved) value=resolved;
  }
  return attribute.call(this,name,value);
};
for (const [type, property] of [[HTMLImageElement,'src'],[HTMLScriptElement,'src'],[HTMLLinkElement,'href'],[HTMLMediaElement,'src'],[HTMLSourceElement,'src'],[HTMLVideoElement,'poster']]) {
  const descriptor=Object.getOwnPropertyDescriptor(type.prototype,property);
  if (descriptor && descriptor.set) Object.defineProperty(type.prototype,property,{...descriptor,set(value){descriptor.set.call(this,resolve(value)||value);}});
}
const originalOpen=XMLHttpRequest.prototype.open;
XMLHttpRequest.prototype.open=function(method,url,...args){const target=resolve(url); if(!target)throw new TypeError('Offline asset unavailable');return originalOpen.call(this,method,target,...args);};
window.__jwmOfflineAssets=Object.keys(assets).length;
})();"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_embedded_data_are_bounded_to_source_assets() {
        assert_eq!(
            resolve(Path::new("run/reports"), "../plots/chart.png"),
            Some(PathBuf::from("run/plots/chart.png"))
        );
        for path in [
            "../../../secret.json",
            ".hidden/key.json",
            "file:///etc/passwd",
            "https://example.com/x.js",
            "%2e%2e/%2e%2e/private.key",
        ] {
            assert!(resolve(Path::new("run"), path).is_none(), "{path}");
        }
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(b"x"), "eA==");
    }
}

#[cfg(test)]
mod browser_tests {
    use super::*;
    use crate::knowledge_ui::source_browser::catalog::scan_roots;
    use jwm_file_core::Cancellation;
    use jwm_knowledge::{local_source, store::Store};
    use std::{
        fs,
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    #[ignore = "requires its own process, private HOME/XDG profile and GTK's built-in chooser"]
    fn native_transient_export_finishes_after_last_window_closes() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()));
        assert!(home.starts_with(std::env::temp_dir()));
        let root = data.join("html-source");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("report.html"), "<p>Original document</p>").unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Detached HTML").unwrap();
        let identity = local_source::root_identity(&root).unwrap();
        store
            .allow_root(space, &root, &identity.key_bytes())
            .unwrap();
        let files = scan_roots(&store.roots(space).unwrap(), &[], &Cancellation::default())
            .unwrap()
            .files;
        let source = Source::from_file(space, &files[0]).unwrap();
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.TransientExport")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::new(&app);
        let preview = gtk::Window::builder()
            .transient_for(&window)
            .destroy_with_parent(true)
            .modal(true)
            .build();
        window.present();
        preview.present();
        let destination = home.join("draft.html");
        present_text(
            source,
            format!("<p>Saved draft {}</p>", "x".repeat(256 * 1024)),
            &preview,
        );
        let chooser = crate::knowledge_ui::tests::save_dialog(
            &preview,
            "knowledge-report.html",
            &destination,
        );
        chooser.connect_unmap({
            let window = window.downgrade();
            move |_| {
                let window = window.clone();
                glib::idle_add_local_once(move || {
                    if let Some(window) = window.upgrade() {
                        window.close();
                    }
                });
            }
        });
        crate::knowledge_ui::tests::run_confirmed_export(&app, chooser);
        assert!(!window.is_visible());
        let html = fs::read_to_string(destination).unwrap();
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("Saved draft"));
        assert!(!html.contains("Original document"));
        assert!(html.ends_with("</html>"));
    }

    #[test]
    #[ignore = "requires isolated XDG profile, Node, Playwright and Chromium"]
    fn exported_html_and_canvas_work_after_sources_are_removed() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let root = data.join(format!("offline-export-{}", std::process::id()));
        fs::create_dir_all(root.join("reports")).unwrap();
        fs::create_dir_all(root.join("plots")).unwrap();
        // A valid small PNG from the native image test fixture.
        let png = [
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 8, 215, 99, 248, 207,
            192, 240, 31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
            96, 130,
        ];
        fs::write(root.join("plots/chart.png"), png).unwrap();
        fs::write(root.join("reports/data.json"), "{\"value\":73}").unwrap();
        fs::write(root.join("reports/style.css"), "body{color:rgb(12,34,56)} #background{width:10px;height:10px;background-image:url('../plots/chart.png')}").unwrap();
        fs::write(root.join("reports/app.js"), "document.getElementById('read').onclick=async()=>{const d=await(await fetch('data.json')).json();document.getElementById('value').textContent=d.value;};").unwrap();
        fs::write(
            root.join("reports/library.js"),
            "export const moduleValue = 19;",
        )
        .unwrap();
        fs::write(
            root.join("reports/module.mjs"),
            "import {moduleValue} from './library.js'; document.body.dataset.module = moduleValue;",
        )
        .unwrap();
        fs::write(root.join("reports/report.html"), "<!doctype html><html><head><link rel=\"stylesheet\" href=\"style.css\"></head><body><h1>Offline report</h1><img alt=\"chart\" src=../plots/chart.png><div id=\"background\"></div><button id=\"read\">Read data</button><output id=\"value\">empty</output><script src=\"app.js\"></script><script type=\"module\" src=\"module.mjs\"></script></body></html>").unwrap();
        fs::write(root.join("reports/report.canvas.tsx"), r#"
            import { Button, H1, Stack } from 'cursor/canvas';
            import { useState } from 'react';
            export default function Report(){
              const [value,setValue]=useState(0);
              return <Stack><H1>Offline Canvas</H1><img alt="canvas chart" src="../plots/chart.png"/><Button onClick={async()=>setValue((await(await fetch('data.json')).json()).value)}>Read Canvas data</Button><div>Value={value}</div></Stack>;
            }
        "#).unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Offline export").unwrap();
        let identity = local_source::root_identity(&root).unwrap();
        store
            .allow_root(space, &root, &identity.key_bytes())
            .unwrap();
        let files = scan_roots(&store.roots(space).unwrap(), &[], &Cancellation::default())
            .unwrap()
            .files;
        let outputs = data.join(format!(
            "offline-html-output-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&outputs).unwrap();
        glib::MainContext::default().block_on(async {
            for (source, target) in [
                ("reports/report.html", "report.html"),
                ("reports/report.canvas.tsx", "canvas.html"),
            ] {
                let file = files
                    .iter()
                    .find(|file| file.relative == Path::new(source))
                    .unwrap();
                let source = Source::from_file(space, file).unwrap();
                let html = document(source, None).await.unwrap();
                assert!(!html.contains("jwm-report://assets/"));
                fs::write(outputs.join(target), html).unwrap();
            }
        });
        fs::remove_dir_all(&root).unwrap();
        let runner = outputs.join("test.cjs");
        fs::write(&runner, BROWSER_TEST).unwrap();
        let result = Command::new("node")
            .arg(&runner)
            .arg(outputs.join("report.html"))
            .arg(outputs.join("canvas.html"))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        println!("{}", String::from_utf8_lossy(&result.stdout));
    }

    const BROWSER_TEST: &str = r#"
const {chromium}=require(process.env.JWM_PLAYWRIGHT_CORE || 'playwright-core');
(async()=>{
 const browser=await chromium.launch({executablePath:process.env.JWM_CHROMIUM_PATH,headless:true,args:['--no-sandbox']});
 try {
  const page=await browser.newPage();
  const network=[];
  page.on('request',request=>{if(/^https?:/.test(request.url()))network.push(request.url());});
  await page.goto(new URL(process.argv[2],'file:///').href);
  let frame=page.frameLocator('iframe');
  await frame.getByRole('heading',{name:'Offline report'}).waitFor();
  await frame.getByRole('button',{name:'Read data',exact:true}).click();
  await frame.locator('#value').filter({hasText:'73'}).waitFor();
  await frame.locator('body[data-module="19"]').waitFor();
  const html=await page.frames()[1].evaluate(()=>({loaded:document.querySelector('img').complete&&document.querySelector('img').naturalWidth>0,color:getComputedStyle(document.body).color,background:getComputedStyle(document.querySelector('#background')).backgroundImage,module:document.body.dataset.module}));
  if(!html.loaded||html.color!=='rgb(12, 34, 56)'||!html.background.startsWith('url("data:')||html.module!=='19')throw Error(JSON.stringify(html));
  await page.goto(new URL(process.argv[3],'file:///').href);
  frame=page.frameLocator('iframe');
  await frame.getByRole('heading',{name:'Offline Canvas'}).waitFor();
  await frame.getByRole('button',{name:'Read Canvas data',exact:true}).click();
  await frame.getByText('Value=73',{exact:true}).waitFor();
  const boundary=await page.frames()[1].evaluate(async()=>{let parentDenied=false,networkDenied=false;try{parent.document.body.dataset.bad='1'}catch{parentDenied=true}try{await fetch('https://outside.invalid')}catch{networkDenied=true}return {parentDenied,networkDenied,image:document.querySelector('img').complete&&document.querySelector('img').naturalWidth>0};});
  if(!boundary.parentDenied||!boundary.networkDenied||!boundary.image||network.length)throw Error(JSON.stringify({boundary,network}));
  console.log(JSON.stringify({html,boundary,network}));
 } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
"#;
}
