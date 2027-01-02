// Loaded only when a permitted browser opens the transfer tab. Never read
// either clipboard or enumerate shared files simply because the tab opened.
const $ = id => document.getElementById(id);
const limit = 64 * 1024 * 1024;
const textLimit = 32 * 1024;

function encode(bytes) {
  let text = "";
  for (let at = 0; at < bytes.length; at += 8192) {
    text += String.fromCharCode(...bytes.subarray(at, at + 8192));
  }
  return btoa(text);
}

function decode(text) {
  const raw = atob(text);
  const bytes = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
  return bytes;
}

export function mount(request, imageSize, hooks) {
  const panel = $("transfer-panel");
  const text = $("clipboard-text");
  const preview = $("clipboard-preview");
  const result = $("clipboard-result");
  const picker = $("upload-picker");
  const progress = $("file-progress");
  const save = $("save-file");
  const outbox = $("outbox");
  const message = value => { $("transfer-message").textContent = value; };
  const handlers = new AbortController();
  const on = (id, event, handler) => $(id).addEventListener(event, handler, { signal: handlers.signal });
  let task, taskKind = null, fileUrl;
  function cleanFile() {
    if (fileUrl) URL.revokeObjectURL(fileUrl);
    fileUrl = null;
    save.hidden = true;
    save.removeAttribute("href");
    save.removeAttribute("download");
    save.textContent = "";
  }

  function busy(value) {
    for (const button of panel.querySelectorAll("button:not(#stop-file)")) button.disabled = value;
    text.readOnly = value;
    if (!value) progress.hidden = true;
    hooks?.onBusy?.(value && taskKind === "file");
  }
  function report(name, amount, size) {
    progress.hidden = false;
    progress.querySelector("progress").value = size ? amount / size : 1;
    message(name + " · " + imageSize(amount) + " / " + imageSize(size));
  }

  async function run(action, kind = "file") {
    if (task || handlers.signal.aborted) return;
    const controller = task = new AbortController();
    taskKind = kind;
    const { signal } = controller;
    busy(true);
    message("正在传输…");
    const api = async (path, body) => {
      if (signal.aborted) throw new Error();
      const { code, data } = await request(path, body, signal);
      if (signal.aborted) throw new Error();
      if (code !== 200 && code !== 204) throw Object.assign(new Error(), { code });
      return data;
    };
    try {
      await action(api);
    } catch (error) {
      if (handlers.signal.aborted) return;
      const errors = {
        204: "没有可读取的文字，可能是受保护的内容或超过 32 KiB",
        401: "连接已到期，请重连", 403: "这台电脑未授予此权限", 404: "找不到文件，请刷新发件箱",
        409: "收件箱已有同名文件，或文件已变化。请改名或刷新后重试。",
        413: "超过大小或会话传输上限", 422: "文字或文件名无效，请检查后再试",
        423: "正在配对，请稍后重试", 429: "上次操作仍在进行，请稍后再试",
        503: "电脑暂时无法访问剪贴板或文件夹",
      };
      message(signal.aborted ? "已取消，请核对已传内容" : errors[error.code] || "传输中断，请先核对电脑再重试");
    } finally {
      if (controller === task) {
        task = null;
        taskKind = null;
        busy(false);
      }
    }
  }

  function clipboardOpen() {
    return !handlers.signal.aborted && !document.hidden && $("session-info").open
      && !panel.hidden && !$("clipboard-tools").hidden;
  }

  function clearPreview() {
    preview.hidden = true;
    result.value = "";
  }

  // Start the write inside the tap, before awaiting the network. WebKit
  // requires this even when the text must be fetched asynchronously.
  async function copyToPhone(value) {
    try {
      const clipboard = navigator.clipboard;
      if (typeof value !== "string" && clipboard?.write && typeof ClipboardItem !== "undefined") {
        const blob = value.then(text => new Blob([text], { type: "text/plain" }));
        // Permission can be denied before the browser observes the item.
        // The original request still reports its own error in run().
        blob.catch(() => {});
        await clipboard.write([new ClipboardItem({ "text/plain": blob })]);
      } else {
        const content = typeof value === "string" ? value : await value;
        if (!clipboardOpen()) return false;
        await clipboard.writeText(content);
      }
      return true;
    } catch {
      return false;
    }
  }

  function manualCopy() {
    result.focus();
    result.select();
    message("未能自动复制，点“复制到手机”重试，或长按选中文字复制");
  }

  function receive(copy) {
    if (!clipboardOpen()) return;
    run(async api => {
      clearPreview();
      message("正在读取电脑剪贴板…");
      const pending = api("/clipboard", { op: "read" }).then(data => {
        if (!clipboardOpen()) throw new Error();
        const value = data?.text;
        if (typeof value !== "string" || !value || value.includes("\0")
            || new TextEncoder().encode(value).length > textLimit) {
          throw Object.assign(new Error(), { code: 204 });
        }
        return value;
      });
      const written = copy && copyToPhone(pending);
      const value = await pending;
      const copied = await written;
      if (!clipboardOpen()) return;
      if (copied) return message("已复制到手机，可在其他应用粘贴");
      result.value = value;
      preview.hidden = false;
      if (copy) manualCopy();
      else message("已取回，点“复制到手机”可在其他应用粘贴");
      // Keep the retry button above the sticky status on short screens.
      preview.scrollIntoView({ block: "nearest" });
    }, "clipboard");
  }
  on("clipboard-receive", "click", () => receive(true));
  on("clipboard-get", "click", () => receive(false));
  on("clipboard-copy", "click", () => {
    if (!clipboardOpen() || preview.hidden || !result.value) return;
    run(async () => {
      const copied = await copyToPhone(result.value);
      if (!clipboardOpen()) return;
      if (copied) message("已复制到手机，可在其他应用粘贴");
      else manualCopy();
    }, "clipboard");
  });
  on("clipboard-send", "click", () => {
    if (!clipboardOpen()) return;
    const value = text.value;
    if (!value) return message("请先输入或粘贴文字");
    if (new TextEncoder().encode(value).length > textLimit) return message("文字超过 32 KiB");
    run(async api => {
      await api("/clipboard", { op: "write", text: value });
      message("已发送到电脑剪贴板，在电脑中粘贴即可");
    }, "clipboard");
  });
  on("upload-file", "click", () => picker.click());
  on("upload-picker", "change", () => {
    const files = Array.from(picker.files || []);
    picker.value = "";
    if (!files.length) return;
    if (files.some(file => file.size > limit)) return message("请选择不超过 64 MiB 的文件");
    cleanFile();
    run(async api => {
      for (let index = 0; index < files.length; index++) {
        const file = files[index];
        const { name, size } = file;
        const label = files.length > 1 ? `[${index + 1}/${files.length}] ${name}` : name;
        const { id, chunk } = await api("/files", { op: "begin", name, size });
        if (!Number.isInteger(chunk) || chunk < 1024 || chunk > 131072) throw new Error();
        let done = false;
        try {
          report(label, 0, size);
          let block = Math.min(chunk, 32768);
          for (let offset = 0; offset < size;) {
            const start = performance.now();
            const bytes = new Uint8Array(await file.slice(offset, offset + block).arrayBuffer());
            if (!bytes.length) throw new Error();
            await api("/files", { op: "append", id, offset, data: encode(bytes) });
            offset += bytes.length;
            report(label, offset, size);
            block = Math.min(chunk, Math.max(8192, Math.floor(bytes.length * 700 / Math.max(1, performance.now() - start))));
          }
          await api("/files", { op: "finish", id });
          done = true;
        } finally {
          if (!done) request("/files", { op: "cancel", id }).catch(() => {});
        }
      }
      message(files.length > 1
        ? `已上传 ${files.length} 个文件到电脑的 JWM Remote/Inbox`
        : files[0].name + " 已存入电脑的 JWM Remote/Inbox");
    }, "file");
  });
  on("stop-file", "click", () => task?.abort());

  function download({ name, size, version }) {
    if (!Number.isSafeInteger(size) || size < 0 || size > limit) return;
    cleanFile();
    run(async api => {
      const parts = [];
      let offset = 0;
      report(name, offset, size);
      do {
        const part = await api("/files", { op: "download", name, version, offset });
        if (part.size !== size || part.data.length > 180000) throw new Error();
        const bytes = decode(part.data);
        if ((!bytes.length && size) || bytes.length > size - offset) throw new Error();
        parts.push(bytes);
        offset += bytes.length;
        report(name, offset, size);
      } while (offset < size);
      fileUrl = URL.createObjectURL(new Blob(parts, { type: "application/octet-stream" }));
      save.href = fileUrl;
      save.download = name;
      save.textContent = "保存到手机 · " + name;
      save.hidden = false;
      message("下载完成，点上方链接保存文件");
    }, "file");
  }
  on("list-files", "click", () => run(async api => {
    cleanFile();
    outbox.replaceChildren();
    const { files } = await api("/files", { op: "list" });
    for (const file of files) {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = file.name + " · " + imageSize(file.size);
      button.addEventListener("click", () => download(file));
      outbox.append(button);
    }
    message(files.length ? "点文件名下载" : "发件箱为空，把文件放到电脑的 JWM Remote/Outbox 即可");
  }, "file"));

  return {
    isBusy: () => !!task && taskKind === "file",
    focusCompose(hint) {
      if (!clipboardOpen()) return;
      if (hint) message(hint);
      text.focus({ preventScroll: true });
    },
    hide() {
      clearPreview();
      if (task && taskKind === "clipboard") task.abort();
    },
    destroy() {
      handlers.abort();
      task?.abort();
      task = null;
      taskKind = null;
      busy(false);
      cleanFile();
      clearPreview();
      picker.value = text.value = "";
      outbox.replaceChildren();
      message("");
    },
  };
}
