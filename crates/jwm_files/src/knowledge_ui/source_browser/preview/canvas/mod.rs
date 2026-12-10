//! Self-contained Canvas TSX reports running inside an opaque-origin frame.
//!
//! The compiler parses the supplied source in the browser. The bundled Canvas
//! runtime executes its output inside the frame and has no native host bridge.

const COMPILER: &str = include_str!("compiler.js");
const RUNTIME: &str = include_str!("runtime.html");

pub(in crate::knowledge_ui) const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// Create a standalone preview without importing files or executing project tools.
/// The caller has already verified the source file and owns its preview lifetime.
#[cfg(test)]
pub(in crate::knowledge_ui) fn document(source: &str, path: &str) -> Result<String, String> {
    build_document(source, path, None)
}

/// Use the caller's verified report-resource directory for static Canvas assets.
pub(in crate::knowledge_ui) fn document_with_assets(
    source: &str,
    path: &str,
    base: &str,
) -> Result<String, String> {
    if !valid_asset_base(base) {
        return Err("Canvas 资源目录地址无效。".into());
    }
    build_document(source, path, Some(base))
}

fn build_document(source: &str, path: &str, base: Option<&str>) -> Result<String, String> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err("Canvas 文件超过 2 MiB 的交互预览上限。".into());
    }
    if path.len() > 4096 {
        return Err("Canvas 文件路径过长。".into());
    }
    let source = javascript_string(source)?;
    let path = javascript_string(path)?;
    let policy = match base {
        Some(_) => {
            "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval'; style-src 'unsafe-inline' jwm-report:; img-src data: blob: jwm-report:; font-src data: jwm-report:; media-src data: blob: jwm-report:; connect-src jwm-report:; object-src 'none'; frame-src 'none'; base-uri jwm-report:; form-action 'none'"
        }
        None => {
            "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none'"
        }
    };
    let base_tag = base.map_or_else(String::new, |base| {
        format!("<base href=\"{}\">", html_attribute(base))
    });
    let head = format!(
        "<head><meta http-equiv=\"Content-Security-Policy\" content=\"{policy}\">{base_tag}"
    );
    let mut inner = RUNTIME.replacen("<head>", &head, 1);
    let asset_base = javascript_string(base.unwrap_or(""))?;
    let compiler = format!("<script>{COMPILER}</script>");
    inner = inner.replacen("<script>", &format!("{compiler}\n<script>"), 1);
    let boot = format!(
        r#"<script>
(function () {{
  "use strict";
  const source = {source};
  const path = {path};
  try {{
    const result = window.StudioTsxCompiler.transform(source, {{
      transforms: ["typescript", "jsx", "imports"],
      jsxRuntime: "classic",
      jsxPragma: "__h",
      jsxFragmentPragma: "__Fragment",
      production: true,
      disableESTransforms: true,
      filePath: path
    }});
    window.dispatchEvent(new MessageEvent("message", {{
      source: window.parent,
      data: {{type: "tsx-preview-run", id: "jwm-canvas", code: result.code, theme: "light", width: "full", assetBaseUrl: {asset_base}}}
    }}));
  }} catch (error) {{
    const root = document.getElementById("root");
    if (root) {{
      root.textContent = "Canvas 编译失败。\n" + String(error && error.message || error);
      root.setAttribute("role", "alert");
    }}
  }}
}})();
</script>"#
    );
    inner = inner.replacen("</body>", &format!("{boot}\n</body>"), 1);
    Ok(format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><style>html,body{{margin:0;height:100%;background:#fafafa}}iframe{{display:block;width:100%;height:100%;border:0}}</style></head><body><iframe title=\"Canvas 交互预览\" sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\" srcdoc=\"{}\"></iframe></body></html>",
        html_attribute(&inner)
    ))
}

fn valid_asset_base(base: &str) -> bool {
    let Some(path) = base.strip_prefix("jwm-report://assets/") else {
        return false;
    };
    if base.len() > 8192 || !base.ends_with('/') {
        return false;
    }
    if path.is_empty() {
        return true;
    }
    for component in path.strip_suffix('/').unwrap_or(path).split('/') {
        if component.is_empty() {
            return false;
        }
        let mut decoded = Vec::with_capacity(component.len());
        let mut raw = component.bytes();
        while let Some(byte) = raw.next() {
            let byte = if byte == b'%' {
                let hex = |byte: u8| char::from(byte).to_digit(16).map(|value| value as u8);
                let (Some(high), Some(low)) = (raw.next().and_then(hex), raw.next().and_then(hex))
                else {
                    return false;
                };
                high * 16 + low
            } else if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                byte
            } else {
                return false;
            };
            if byte == b'/' || byte == b'\\' || byte.is_ascii_control() {
                return false;
            }
            decoded.push(byte);
        }
        if decoded == b"." || decoded == b".." {
            return false;
        }
    }
    true
}

fn javascript_string(value: &str) -> Result<String, String> {
    serde_json::to_string(value)
        .map(|json| {
            json.replace('<', "\\u003c")
                .replace('>', "\\u003e")
                .replace('&', "\\u0026")
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029")
        })
        .map_err(|error| error.to_string())
}

fn html_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_is_encoded_inside_opaque_sandbox() {
        let source = "export default function App(){ return <div>{\"</script><script>parent.pwned=1</script>\"}</div> }";
        let document = document(source, "report.canvas.tsx").unwrap();
        assert!(document.contains("sandbox=\"allow-scripts\""));
        assert!(!document.contains("allow-same-origin"));
        assert!(document.contains("connect-src 'none'"));
        assert!(!document.contains("parent.pwned=1</script>"));
        assert!(document.contains("\\u003c/script\\u003e"));
    }

    #[test]
    fn oversized_sources_and_paths_are_rejected() {
        assert!(document(&"x".repeat(MAX_SOURCE_BYTES + 1), "report.canvas.tsx").is_err());
        assert!(document("export default () => <div />", &"x".repeat(4097)).is_err());
    }

    #[test]
    fn assets_use_only_the_verified_report_scheme_and_encoded_base() {
        let page = document_with_assets(
            "export default () => <img src=\"../plots/chart.png\" />",
            "report.canvas.tsx",
            "jwm-report://assets/experiment/reports%20one/",
        )
        .unwrap();
        assert!(page.contains("connect-src jwm-report:"));
        assert!(page.contains("img-src data: blob: jwm-report:"));
        assert!(
            page.contains(
                "assetBaseUrl: &quot;jwm-report://assets/experiment/reports%20one/&quot;"
            )
        );
        assert!(!page.contains("script-src 'unsafe-inline' 'unsafe-eval' jwm-report:"));
        for base in [
            "https://external.invalid/assets/",
            "file:///home/user/",
            "jwm-report://other/assets/",
            "jwm-report://assets/report/?escape=1",
            "jwm-report://assets/../private/",
            "jwm-report://assets/%2e%2e/private/",
            "jwm-report://assets/sub%2ffolder/",
            "jwm-report://assets/sub%5cfolder/",
            "jwm-report://assets/sub%00folder/",
            "jwm-report://assets/duplicate//",
            "jwm-report://assets/%zz/",
            "jwm-report://assets/space folder/",
            "jwm-report://assets/not-a-directory",
        ] {
            assert!(
                document_with_assets("export default () => <div/>", "test", base).is_err(),
                "{base}"
            );
        }
    }

    #[test]
    #[ignore = "requires Node, JWM_PLAYWRIGHT_CORE, and JWM_CHROMIUM_PATH"]
    fn sandboxed_canvas_renders_buttons_tables_and_charts() {
        use std::{
            fs,
            process::Command,
            time::{SystemTime, UNIX_EPOCH},
        };
        let path = std::env::temp_dir().join(format!(
            "jwm-canvas-browser-{}-{}.html",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = r#"import { Stack, H1, Text, Button, Table, LineChart, useState } from "cursor/canvas";
export default function Counter() {
  const [count,setCount] = useState(0);
  return <Stack><H1>Canvas runtime acceptance</H1><Text>Count={count}</Text><Button onClick={() => setCount(count + 1)}>Increase</Button><Table headers={["metric","value"]} rows={[["score",count]]}/><LineChart categories={["a","b"]} series={[{name:"score",data:[1,2]}]}/></Stack>;
}"#;
        fs::write(&path, document(source, "acceptance.canvas.tsx").unwrap()).unwrap();
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/knowledge_ui/source_browser/preview/canvas/browser-test.cjs");
        let output = Command::new("node")
            .arg(script)
            .arg(&path)
            .output()
            .expect("Canvas browser verification");
        fs::remove_file(path).unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{}", String::from_utf8_lossy(&output.stdout));
    }
}
