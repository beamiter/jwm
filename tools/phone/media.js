// The HTTPS relay carries a byte stream, not HTTP chunks as messages. Split
// headers and coalesced frames are both common on mobile networks.
const HEADER = 24;
const MAX_UNIT = 4 * 1024 * 1024;
const MAX_LAG_MS = 1700;
const RECEIPT_INTERVAL_MS = 85;

export async function* records(reader) {
  let packet = new Uint8Array(HEADER);
  let offset = 0;
  let header = null;
  let started = 0;
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) throw new Error("stream closed");
      const received = performance.now();
      for (let at = 0; at < value.length;) {
        const take = Math.min(value.length - at, packet.length - offset);
        packet.set(value.subarray(at, at + take), offset);
        offset += take;
        at += take;
        if (offset !== packet.length) continue;
        if (!header) {
          header = new DataView(packet.buffer);
          started = received;
          const length = header.getUint32(0);
          if (length > MAX_UNIT) throw new Error("oversize frame");
          packet = new Uint8Array(length);
          offset = 0;
          if (length) continue;
        }
        yield { header, data: packet, transferMs: received - started };
        packet = new Uint8Array(HEADER);
        offset = 0;
        header = null;
      }
    }
  } finally {
    reader.cancel().catch(() => {});
  }
}

function streamParams(owner) {
  if (!owner.monitorVideo) return undefined;
  const params = {};
  if (owner.monitor && owner.layout) {
    const idx = owner.layout.monitors.indexOf(owner.monitor);
    if (idx >= 0) params.monitor = idx;
  }
  if (Number.isInteger(owner.requestMs) && owner.requestMs >= 0) {
    params.rtt_ms = owner.requestMs;
  }
  return Object.keys(params).length ? params : undefined;
}

async function* receive(owner, signal) {
  const headers = { Authorization: "Bearer " + owner.token, "Content-Type": "application/json" };
  if (owner.layout) headers["X-JWM-Layout"] = "1";
  const params = streamParams(owner);
  const response = await fetch("/stream", {
    method: "POST", headers, body: params && JSON.stringify(params),
    mode: "same-origin", credentials: "omit", redirect: "error",
    cache: "no-store", referrerPolicy: "same-origin", signal,
  });
  if (response.status !== 200) {
    yield { status: response.status };
    return;
  }
  yield* records(response.body.getReader());
}

export async function play(owner, canvas, controller, current, feedback) {
  const config = { codec: owner.video, optimizeForLatency: true };
  const supported = await VideoDecoder.isConfigSupported(config);
  if (!supported.supported) return 415;
  const active = () => current() && !controller.signal.aborted;
  const relay = new AbortController();
  let local = null, sink = null, timer, keptDirect = false;
  const pauseOrClose = () => {
    clearTimeout(timer);
    relay.abort();
    sink?.detach();
    sink = null;
    if (local && owner.keepDirectOnAbort && owner.directVideoPause && local.isOpen() && current()
        && !owner.directAbort?.signal.aborted) {
      keptDirect = true;
      const target = local;
      if (!owner.directPause) {
        const pending = target.call("video", { paused: true })
          .then(({ code }) => { if (code !== 204 && owner.direct === target) target.close(); })
          .catch(() => { if (owner.direct === target) target.close(); })
          .finally(() => { if (owner.directPause === pending) owner.directPause = null; });
        owner.directPause = pending;
      }
    } else if (local) {
      const target = local;
      local = null;
      target.close();
      if (owner.direct === target) owner.direct = null;
      owner.directInput = null;
    }
  };
  if (!active()) return;
  controller.signal.addEventListener("abort", pauseOrClose, { once: true });

  // Keep the first route playing while testing a second one. A blocked UDP
  // path, unsupported WebRTC or a full host must never stall initial video.
  async function probe() {
    if (!active() || relay.signal.aborted) return;
    try {
      const { connect } = await import("/direct.js");
      if (!active() || relay.signal.aborted) return;
      const directSignal = owner.directVideoPause
        ? (owner.directAbort ??= new AbortController()).signal
        : controller.signal;
      let path;
      path = await connect(owner, directSignal, () => {
        if (owner.direct === path) {
          owner.direct = null;
          owner.directInput = null;
          owner.directPause = null;
          owner.onDirectClose?.();
        }
      });
      if (!active() || relay.signal.aborted) return path.close();
      local = path;
      relay.abort();
    } catch {
      if (!active() || relay.signal.aborted) return;
      owner.directRetry = performance.now() + 60000;
      timer = setTimeout(probe, 60000);
    }
  }
  function firstPaint() {
    if (owner.services.direct && typeof RTCPeerConnection !== "undefined") {
      timer = setTimeout(probe, Math.max(0, owner.directRetry - performance.now()));
    }
  }
  try {
    // Reuse an already open WebRTC DataChannel that was paused during zoom.
    if (owner.direct?.isOpen() && owner.directVideoPause) {
      local = owner.direct;
      if (owner.directPause) await owner.directPause;
      if (!active()) return;
      if (local.isOpen()) {
        const params = streamParams(owner);
        owner.videoCropped = params?.monitor != null;
        sink = local.openVideo();
        const { code } = await local.call("video", { paused: false, ...(params || {}) });
        if (!active()) return;
        if (code === 409) return 409;
        if (code === 400 && owner.monitor) return 400;
        if (code !== 204) throw new Error("resume rejected");
        const resumed = () => {
          owner.directInput = action => local.call("input", action);
          document.getElementById("route").textContent = "局域网直连";
        };
        return await render(owner, canvas, controller, current, config,
          data => local.call("feedback", data), resumed, sink.reader);
      }
      local = null;
    }

    owner.videoCropped = streamParams(owner)?.monitor != null;
    try {
      const code = await render(owner, canvas, relay, active, config, feedback, firstPaint);
      if (!local || !active()) return code;
    } catch (error) {
      if (!local || !active()) throw error;
    }
    const params = streamParams(owner);
    owner.videoCropped = params?.monitor != null;
    sink = local.openVideo();
    const { code } = await local.call("start", params);
    if (!active()) return;
    if (code === 409) return 409;
    if (code === 400 && owner.monitor) return 400;
    if (code !== 204) throw new Error("upgrade rejected");
    owner.direct = local;
    const connected = () => {
      owner.directInput = action => local.call("input", action);
      document.getElementById("route").textContent = "局域网直连";
    };
    return await render(owner, canvas, controller, current, config,
      data => local.call("feedback", data), connected, sink.reader);
  } catch (error) {
    if (local && !keptDirect) {
      owner.directFailed = true;
    }
    throw error;
  } finally {
    controller.signal.removeEventListener("abort", pauseOrClose);
    if (!keptDirect) {
      clearTimeout(timer);
      relay.abort();
      sink?.detach();
      if (local) {
        local.close();
        if (owner.direct === local) owner.direct = null;
        owner.directInput = null;
      }
    }
  }
}

async function render(owner, canvas, controller, current, config, feedback, firstPaint, reader) {
  delete canvas.dataset.target;
  delete canvas.dataset.fps;
  owner.stats = null;
  const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true });
  if (!ctx) throw new Error("no canvas");
  const signal = controller.signal;
  let timer, paintTimer, receiptTimer, receiptDue, sending = false, decoded = 0, stream = 0, frames = 0;
  let delay = 0, fastest = Infinity, at = performance.now(), bytes = 0;
  const rates = [];
  // decodeQueueSize can reach zero as soon as the codec accepts work.
  // Track every submitted picture through paint, in baseline H.264 order.
  const pending = [];
  const live = () => current() && !signal.aborted;
  const timeout = () => {
    clearTimeout(timer);
    timer = setTimeout(() => controller.abort(), 3900);
  };
  // A still desktop can send heartbeats indefinitely. Once a picture is
  // due, neither heartbeats nor another output may extend its deadline.
  const watchPaint = () => {
    clearTimeout(paintTimer);
    if (pending.length) {
      const remaining = pending[0].deadline - performance.now();
      if (remaining <= 0) return controller.abort();
      paintTimer = setTimeout(() => controller.abort(), Math.ceil(remaining));
    }
  };
  // Acknowledge only painted frames. Never let a burst of receipts starve
  // gestures for an HTTP connection. Heartbeats also renew an idle stream.
  const confirm = async () => {
    receiptTimer = null;
    receiptDue = null;
    if (sending || !live() || !decoded) return;
    sending = true;
    const sequence = decoded;
    const sent = performance.now();
    try {
      // Only use recent samples. Browsers and proxies may combine a whole
      // picture into one read, in which case there is no timing signal.
      const speeds = rates.filter(sample => sent - sample.at < 1800)
        .map(sample => sample.kbps).sort((a, b) => a - b);
      const rate = speeds[Math.floor(speeds.length / 2)] || 0;
      const { code } = await feedback({ stream, sequence, delay, queue: pending.length, rate });
      if (!live()) return;
      if (code === 401 || code === 423 || code === 410 || (reader && !code)) return controller.abort();
      if (code === 204) owner.requestMs = Math.round(performance.now() - sent);
    } catch {
      // The next receipt also covers this one. Server credit bounds retries.
    } finally {
      sending = false;
      if (decoded !== sequence && live()) scheduleReceipt();
    }
  };
  const scheduleReceipt = () => {
    // Batch from the first new draw even if the previous reply is pending.
    // Overlap the wait with that round trip, without concurrent requests.
    if (receiptTimer != null) return;
    const now = performance.now();
    receiptDue ??= now + RECEIPT_INTERVAL_MS;
    if (!sending) receiptTimer = setTimeout(confirm, Math.max(0, Math.ceil(receiptDue - now)));
  };
  const decoder = new VideoDecoder({
    output(frame) {
      try {
        if (!live()) return;
        if (pending[0]?.sequence !== frame.timestamp) return controller.abort();
        if (!firstPaint && performance.now() >= pending[0].deadline) return controller.abort();
        const w = frame.displayWidth, h = frame.displayHeight;
        if (!w || !h || w > 1280 || h > 960) return controller.abort();
        if (canvas.width !== w || canvas.height !== h) {
          canvas.width = w;
          canvas.height = h;
          document.getElementById("resolution").textContent = w + " × " + h;
        }
        ctx.drawImage(frame, 0, 0);
        canvas.hidden = false;
        owner.onVideoFrame?.();
        if (firstPaint) {
          firstPaint();
          firstPaint = null;
        }
        pending.shift();
        watchPaint();
        decoded = frame.timestamp;
        frames++;
        scheduleReceipt();
      } catch {
        controller.abort();
      } finally {
        frame.close();
      }
    },
    error() { controller.abort(); },
  });
  try {
    decoder.configure(config);
    timeout();
    // Some mobile decoders accept a codec but never produce a first frame.
    // Heartbeats alone must not keep an old JPEG on screen indefinitely.
    paintTimer = setTimeout(() => controller.abort(), 3200);
    let expected = 1;
    const source = reader ? records(reader) : receive(owner, signal);
    for await (const { status, header, data, transferMs } of source) {
      if (!live()) break;
      if (status) return status;
      const sequence = header.getUint32(8);
      const kind = header.getUint16(16);
      if (sequence !== expected++ || (stream && header.getUint32(4) !== stream)) {
        throw new Error("video discontinuity");
      }
      stream = header.getUint32(4);
      if (kind >= 400) return kind;
      timeout();
      const now = performance.now();
      const difference = now - header.getUint32(12);
      fastest = Math.min(difference, fastest);
      delay = Math.round(difference - fastest);
      if (kind === 0) {
        if (!firstPaint && !pending.length) {
          decoded = sequence;
          scheduleReceipt();
        }
      } else {
        if (pending.length >= 10 || delay > MAX_LAG_MS) throw new Error("decoder behind");
        if (data.length >= 2048 && transferMs > 0) {
          rates.push({ at: now, kbps: Math.round(data.length * 8 / Math.max(1, transferMs)) });
          if (rates.length > 5) rates.shift();
        }
        owner.imageBytes += data.length;
        bytes += data.length;
        pending.push({ sequence, deadline: now + MAX_LAG_MS });
        if (!firstPaint && pending.length === 1) watchPaint();
        decoder.decode(new EncodedVideoChunk({ type: kind === 1 ? "key" : "delta", timestamp: sequence, data }));
      }
      const elapsed = now - at;
      if (elapsed >= 850) {
        const fps = Math.round(frames * 1000 / elapsed);
        const kbps = Math.round(bytes * 8 / elapsed);
        const target = header.getUint16(18);
        owner.stats = { fps, kbps, target, budget: header.getUint32(20) };
        canvas.dataset.fps = String(fps);
        canvas.dataset.target = String(target);
        bytes = frames = 0;
        at = now;
      }
    }
    throw new Error("stream interrupted");
  } finally {
    clearTimeout(receiptTimer);
    clearTimeout(paintTimer);
    clearTimeout(timer);
    controller.abort();
    if (decoder.state !== "closed") decoder.close();
  }
}
