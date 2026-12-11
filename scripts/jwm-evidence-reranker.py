#!/usr/bin/env python3
"""Serve the pinned local evidence reranker on an IPv4 loopback socket."""

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import socket
import threading

import numpy as np
import onnxruntime as ort
from tokenizers import Tokenizer


PROTOCOL = "jwm-evidence-reranker-v1"
MODEL_SHA256 = "e9d8ebf845c413e981c175bfe49a3bfa9b3dcce2a3ba54875ee5df5a58639fbe"
TOKENIZER_SHA256 = "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66"
MAX_BODY_BYTES = 1024 * 1024
MAX_PASSAGES = 94
MAX_PASSAGE_BYTES = 1360
MAX_QUESTION_BYTES = 512


class CrossEncoder:
    """The same question/excerpt scorer used by the offline benchmark."""

    def __init__(self, model, tokenizer, threads):
        self.tokens = Tokenizer.from_file(str(tokenizer))
        self.tokens.enable_truncation(max_length=384, strategy="only_second")
        self.tokens.enable_padding(pad_id=0, pad_token="[PAD]")
        options = ort.SessionOptions()
        options.intra_op_num_threads = threads
        options.inter_op_num_threads = 1
        self.session = ort.InferenceSession(
            str(model), sess_options=options, providers=["CPUExecutionProvider"]
        )
        self.inputs = [item.name for item in self.session.get_inputs()]

    def score(self, question, candidates):
        result = []
        for start in range(0, len(candidates), 16):
            texts = [item["text"] for item in candidates[start:start + 16]]
            tokens = self.tokens.encode_batch([(question, text) for text in texts])
            feed = {
                "input_ids": np.asarray([token.ids for token in tokens], dtype=np.int64),
                "attention_mask": np.asarray(
                    [token.attention_mask for token in tokens], dtype=np.int64
                ),
                "token_type_ids": np.asarray(
                    [token.type_ids for token in tokens], dtype=np.int64
                ),
            }
            logits = self.session.run(
                None, {name: feed[name] for name in self.inputs}
            )[0].ravel()
            if len(logits) != len(texts) or not np.all(np.isfinite(logits)):
                raise ValueError("The local ranker returned invalid scores")
            result.extend(float(value) for value in logits)
        return result


def file_sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def pinned_file(path, expected):
    if not path.is_file() or file_sha256(path) != expected:
        raise ValueError(f"Expected digest {expected} for {path}")
    return path


def bounded_input(payload):
    if not isinstance(payload, dict) or set(payload) != {"question", "passages"}:
        raise ValueError("Expected question and passages")
    question, passages = payload["question"], payload["passages"]
    if (
        not isinstance(question, str)
        or not question.strip()
        or len(question.encode("utf-8")) > MAX_QUESTION_BYTES
        or not isinstance(passages, list)
        or not 1 <= len(passages) <= MAX_PASSAGES
        or any(
            not isinstance(text, str)
            or not text.strip()
            or len(text.encode("utf-8")) > MAX_PASSAGE_BYTES
            for text in passages
        )
    ):
        raise ValueError("Question or passage budget exceeded")
    return question, passages


class RerankerServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = False

    def __init__(self, port, ranker):
        self.ranker = ranker
        self.scoring_lock = threading.Lock()
        self.metadata = {
            "protocol": PROTOCOL,
            "model_sha256": MODEL_SHA256,
            "tokenizer_sha256": TOKENIZER_SHA256,
        }
        super().__init__(("127.0.0.1", port), RerankerHandler)


class RerankerHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.connection.settimeout(15)

    def log_message(self, _format, *_args):
        pass

    def reply(self, status, payload):
        body = json.dumps(payload, allow_nan=False, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/status":
            self.reply(404, {"error": "Unknown endpoint"})
            return
        self.reply(200, self.server.metadata)

    def do_POST(self):
        if self.path != "/score":
            self.reply(404, {"error": "Unknown endpoint"})
            return
        length = self.headers.get("Content-Length")
        if self.headers.get("Transfer-Encoding") or length is None or not length.isdecimal():
            self.reply(400, {"error": "A fixed Content-Length is required"})
            return
        size = int(length)
        if not 2 <= size <= MAX_BODY_BYTES:
            self.reply(413, {"error": "Request body exceeds the budget"})
            return
        try:
            body = self.rfile.read(size)
            if len(body) != size:
                raise ValueError("Incomplete request")
            question, passages = bounded_input(json.loads(body))
        except (ValueError, UnicodeError, socket.timeout):
            self.reply(400, {"error": "Invalid evidence request"})
            return
        try:
            with self.server.scoring_lock:
                scores = self.server.ranker.score(
                    question, [{"text": text} for text in passages]
                )
            if len(scores) != len(passages) or not all(math.isfinite(value) for value in scores):
                raise ValueError("Invalid score count or value")
        except Exception:
            self.reply(500, {"error": "Local ranking failed"})
            return
        self.reply(200, {**self.server.metadata, "scores": scores})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", required=True, type=Path)
    parser.add_argument("--tokenizer", required=True, type=Path)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--threads", type=int, default=4)
    args = parser.parse_args()
    if not 0 <= args.port <= 65535 or not 1 <= args.threads <= 16:
        parser.error("Port must be in 0..65535 and threads in 1..16")
    try:
        model = pinned_file(args.model, MODEL_SHA256)
        tokenizer = pinned_file(args.tokenizer, TOKENIZER_SHA256)
    except ValueError as error:
        parser.error(str(error))
    ranker = CrossEncoder(model, tokenizer, args.threads)
    with RerankerServer(args.port, ranker) as server:
        print(json.dumps({
            **server.metadata,
            "listen": f"127.0.0.1:{server.server_port}",
        }), flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
