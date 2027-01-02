// An optional upgrade of an already authorized video stream. Offer only
// the application channel. No camera, microphone, TURN or external ICE.
export async function connect(owner, signal, onClose) {
  const pc = new RTCPeerConnection({ iceServers: [] });
  const channel = pc.createDataChannel("jwm-remote-v1", { ordered: true });
  channel.binaryType = "arraybuffer";
  const request = new AbortController();
  const waiting = new Map();
  let videoController = null, acceptVideo = false, closed = false, number = 0, opened, refused;
  const detachVideo = () => {
    acceptVideo = false;
    const current = videoController;
    videoController = null;
    if (current) {
      try { current.close(); } catch {}
    }
  };
  const openVideo = () => {
    detachVideo();
    let current;
    const readable = new ReadableStream({
      start(controller) { current = controller; },
      cancel() {
        if (videoController === current) {
          videoController = null;
          acceptVideo = false;
        }
      },
    }, { highWaterMark: 5 * 1024 * 1024, size: chunk => chunk.byteLength });
    videoController = current;
    acceptVideo = true;
    return {
      reader: readable.getReader(),
      detach() {
        if (videoController === current) detachVideo();
      },
    };
  };
  const close = () => {
    if (closed) return;
    closed = true;
    acceptVideo = false;
    signal.removeEventListener("abort", close);
    request.abort();
    clearTimeout(deadline);
    for (const end of waiting.values()) end(0);
    refused?.(new Error("local path unavailable"));
    const current = videoController;
    videoController = null;
    if (current) {
      try { current.error(new Error("local path closed")); } catch {}
    }
    channel.close();
    pc.close();
    onClose?.();
  };
  const deadline = setTimeout(close, 2800);
  channel.onclose = channel.onerror = close;
  pc.onconnectionstatechange = () => {
    if (["closed", "failed", "disconnected"].includes(pc.connectionState)) close();
  };
  channel.onmessage = event => {
    if (closed) return;
    if (event.data instanceof ArrayBuffer) {
      if (event.data.byteLength > 16384) return close();
      if (!acceptVideo || !videoController) return;
      if (videoController.desiredSize <= 0) return close();
      videoController.enqueue(new Uint8Array(event.data));
      return;
    }
    try {
      const { id, code } = JSON.parse(event.data);
      if (!waiting.has(id) || !Number.isInteger(code)) return close();
      waiting.get(id)(code);
    } catch { close(); }
  };
  // Ordered reliable delivery, with exactly one application-level reply.
  // Never resend an unconfirmed operation via a different transport.
  function call(op, data) {
    return new Promise(resolve => {
      if (closed || channel.readyState !== "open" || waiting.size >= 8) {
        close();
        return resolve({ code: 0 });
      }
      const id = ++number;
      const timer = setTimeout(close, 1800);
      waiting.set(id, code => {
        waiting.delete(id);
        clearTimeout(timer);
        resolve({ code });
      });
      try { channel.send(JSON.stringify({ id, op, data })); }
      catch { close(); }
    });
  }
  signal.addEventListener("abort", close, { once: true });
  try {
    if (signal.aborted) throw new Error("cancelled");
    channel.onopen = () => opened?.();
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    // Use the initial SDP, without gathered local candidates. The browser
    // starts checks only against the approved desktop address in the answer.
    const headers = { Authorization: "Bearer " + owner.token, "Content-Type": "application/json" };
    if (owner.layout) headers["X-JWM-Layout"] = "1";
    const response = await fetch("/direct", {
      method: "POST", headers, mode: "same-origin", credentials: "omit", redirect: "error",
      cache: "no-store", referrerPolicy: "same-origin", signal: request.signal,
      body: JSON.stringify({ sdp: offer.sdp }),
    });
    if (response.status !== 200 || closed) throw new Error("local path unavailable");
    await pc.setRemoteDescription(await response.json());
    if (!closed && channel.readyState !== "open") {
      await new Promise((resolve, reject) => { opened = resolve; refused = reject; });
    }
    if (closed) throw new Error("local path unavailable");
    clearTimeout(deadline);
    return { openVideo, detachVideo, call, close, isOpen: () => !closed && channel.readyState === "open" };
  } catch (error) {
    close();
    throw error;
  }
}
