// An optional upgrade of an already authorized video stream. Offer only
// the application channel. No camera, microphone, TURN or external ICE.
export async function connect(owner, signal) {
  const pc = new RTCPeerConnection({ iceServers: [] });
  const channel = pc.createDataChannel("jwm-remote-v1", { ordered: true });
  channel.binaryType = "arraybuffer";
  const request = new AbortController();
  const waiting = new Map();
  let stream, closed = false, number = 0, opened, refused;
  const reader = new ReadableStream({
    start(controller) { stream = controller; },
    cancel() { close(); },
  }, { highWaterMark: 5 * 1024 * 1024, size: chunk => chunk.byteLength }).getReader();
  const close = () => {
    if (closed) return;
    closed = true;
    signal.removeEventListener("abort", close);
    request.abort();
    clearTimeout(deadline);
    for (const end of waiting.values()) end(0);
    refused?.(new Error("local path unavailable"));
    stream.error(new Error("local path closed"));
    channel.close();
    pc.close();
  };
  const deadline = setTimeout(close, 2800);
  channel.onclose = channel.onerror = close;
  pc.onconnectionstatechange = () => {
    if (["closed", "failed", "disconnected"].includes(pc.connectionState)) close();
  };
  channel.onmessage = event => {
    if (closed) return;
    if (event.data instanceof ArrayBuffer) {
      if (event.data.byteLength > 16384 || stream.desiredSize <= 0) return close();
      stream.enqueue(new Uint8Array(event.data));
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
      if (closed || channel.readyState !== "open" || waiting.size >= 4) {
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
    return { reader, call, close };
  } catch (error) {
    close();
    throw error;
  }
}
