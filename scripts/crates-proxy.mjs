// Local HTTP bridge to the crates.io sparse index.
//
// The host's schannel provider cannot acquire credentials, so Cargo's vendored
// libcurl cannot talk HTTPS. Node uses its own OpenSSL, so this server
// terminates plain HTTP on loopback and proxies upstream over TLS for Cargo.
// Responses are cached on disk and retried, because the upstream connection is
// intermittently dropped in this environment.
import http from "node:http";
import https from "node:https";
import fs from "node:fs";
import path from "node:path";
import { pipeline } from "node:stream/promises";

const PORT = Number(process.env.SDS_PROXY_PORT || 8765);
const UPSTREAM_INDEX = "https://index.crates.io";
const UPSTREAM_CRATES = "https://static.crates.io/crates";
const PREFIX = "/index";
const DL = "/dl";
const CACHE = path.resolve(process.env.SDS_PROXY_CACHE || ".cargo-home/proxy-cache");
const ATTEMPTS = 5;

fs.mkdirSync(CACHE, { recursive: true });

const agent = new https.Agent({ keepAlive: true, maxSockets: 8 });

function cachePathFor(url) {
  const safe = url.replace(/^https?:\/\//, "").replace(/[^A-Za-z0-9._/-]/g, "_");
  return path.join(CACHE, safe);
}

function fetchUpstream(url, attempt = 1) {
  return new Promise((resolve, reject) => {
    const request = https.get(
      url,
      { agent, headers: { "user-agent": "steamserver-downloader-build" }, timeout: 30000 },
      (response) => resolve(response),
    );
    request.on("timeout", () => request.destroy(new Error("upstream timeout")));
    request.on("error", (error) => {
      if (attempt < ATTEMPTS) {
        setTimeout(() => resolve(fetchUpstream(url, attempt + 1)), 300 * attempt);
      } else {
        reject(error);
      }
    });
  });
}

async function sendUpstream(url, res, rewriteConfig) {
  const cached = cachePathFor(url);
  try {
    const body = await fs.promises.readFile(cached);
    if (rewriteConfig) {
      serveConfig(body, res);
    } else {
      res.writeHead(200, { "content-type": "application/octet-stream" });
      res.end(body);
    }
    return;
  } catch {
    // not cached yet
  }
  let upstreamRes;
  try {
    upstreamRes = await fetchUpstream(url);
  } catch (error) {
    // A stale index entry may legitimately be absent upstream (404).
    res.writeHead(502, { "content-type": "text/plain" });
    res.end(`proxy error: ${error.message}`);
    return;
  }
  if (upstreamRes.statusCode !== 200) {
    res.writeHead(upstreamRes.statusCode || 502, { "content-type": "text/plain" });
    res.end("upstream status");
    upstreamRes.resume();
    return;
  }
  const chunks = [];
  try {
    for await (const chunk of upstreamRes) chunks.push(chunk);
  } catch (error) {
    res.writeHead(502, { "content-type": "text/plain" });
    res.end(`proxy stream error: ${error.message}`);
    return;
  }
  const body = Buffer.concat(chunks);
  await fs.promises.mkdir(path.dirname(cached), { recursive: true });
  await fs.promises.writeFile(cached, body).catch(() => {});
  if (rewriteConfig) {
    serveConfig(body, res);
  } else {
    res.writeHead(200, { "content-type": "application/octet-stream" });
    res.end(body);
  }
}

function serveConfig(body, res) {
  let parsed;
  try {
    parsed = JSON.parse(body.toString("utf8"));
  } catch {
    res.writeHead(502, { "content-type": "text/plain" });
    res.end("invalid upstream config");
    return;
  }
  parsed.dl = `http://127.0.0.1:${PORT}${DL}`;
  parsed.api = `http://127.0.0.1:${PORT}/api`;
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify(parsed));
}

const server = http.createServer((req, res) => {
  const url = req.url || "/";
  if (url === "/health") {
    res.writeHead(200, { "content-type": "text/plain" });
    res.end("ok");
  } else if (url === "/api") {
    res.writeHead(200, { "content-type": "application/json" });
    res.end("{}");
  } else if (url === `${PREFIX}/config.json`) {
    void sendUpstream(`${UPSTREAM_INDEX}/config.json`, res, true);
  } else if (url.startsWith(`${PREFIX}/`)) {
    void sendUpstream(`${UPSTREAM_INDEX}/${url.slice(PREFIX.length + 1)}`, res, false);
  } else {
    const download = url.match(/^\/dl\/([^/]+)\/([^/]+)\/download$/);
    if (download) {
      void sendUpstream(
        `${UPSTREAM_CRATES}/${download[1]}/${download[1]}-${download[2]}.crate`,
        res,
        false,
      );
    } else {
      res.writeHead(404, { "content-type": "text/plain" });
      res.end("not found");
    }
  }
});

server.on("clientError", (_error, socket) => socket.destroy());
server.listen(PORT, "127.0.0.1", () => {
  console.log(`crates proxy listening on http://127.0.0.1:${PORT}`);
});
