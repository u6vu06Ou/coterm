import http, { type IncomingHttpHeaders, type IncomingMessage, type ServerResponse } from "node:http";
import type { Duplex } from "node:stream";

export interface LoopbackAccessProxy {
  origin: string;
  close: () => Promise<void>;
}

/**
 * Test-only loopback equivalent of the identity header that Tailscale Serve
 * adds in production. Chromium does not let Playwright add headers to a native
 * WebSocket handshake, so both HTTP and /live traffic go through this proxy.
 * The target remains the real, unmodified Coterm web server and Access gate.
 */
export async function startTailscaleLoopbackProxy(targetOrigin: string, login: string): Promise<LoopbackAccessProxy> {
  const target = new URL(targetOrigin);
  if (target.protocol !== "http:" || !["127.0.0.1", "localhost", "[::1]"].includes(target.hostname)) {
    throw new Error("The synthetic Access proxy only supports a loopback HTTP target.");
  }
  const sockets = new Set<Duplex>();
  const headersFor = (headers: IncomingHttpHeaders): IncomingHttpHeaders => ({
    ...headers,
    host: target.host,
    origin: target.origin,
    "tailscale-user-login": login,
  });
  const targetPort = Number(target.port || 80);
  const server = http.createServer((request: IncomingMessage, response: ServerResponse) => {
    const upstream = http.request({
      hostname: target.hostname,
      port: targetPort,
      method: request.method,
      path: request.url,
      headers: headersFor(request.headers),
    }, (upstreamResponse) => {
      response.writeHead(upstreamResponse.statusCode ?? 502, upstreamResponse.statusMessage, upstreamResponse.headers);
      upstreamResponse.pipe(response);
    });
    upstream.on("error", () => {
      if (!response.headersSent) response.writeHead(502);
      response.end();
    });
    request.pipe(upstream);
  });
  server.on("connection", (socket) => {
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));
  });
  server.on("upgrade", (request, clientSocket, head) => {
    sockets.add(clientSocket);
    clientSocket.on("close", () => sockets.delete(clientSocket));
    const upstream = http.request({
      hostname: target.hostname,
      port: targetPort,
      method: request.method,
      path: request.url,
      headers: headersFor(request.headers),
    });
    upstream.on("upgrade", (upstreamResponse, upstreamSocket, upstreamHead) => {
      sockets.add(upstreamSocket);
      upstreamSocket.on("close", () => sockets.delete(upstreamSocket));
      const responseHeaders: string[] = [];
      for (let index = 0; index < upstreamResponse.rawHeaders.length; index += 2) {
        responseHeaders.push(`${upstreamResponse.rawHeaders[index]}: ${upstreamResponse.rawHeaders[index + 1]}`);
      }
      clientSocket.write([
        `HTTP/1.1 ${upstreamResponse.statusCode ?? 101} ${upstreamResponse.statusMessage ?? "Switching Protocols"}`,
        ...responseHeaders,
        "\r\n",
      ].join("\r\n"));
      if (head.length > 0) upstreamSocket.write(head);
      if (upstreamHead.length > 0) clientSocket.write(upstreamHead);
      upstreamSocket.pipe(clientSocket);
      clientSocket.pipe(upstreamSocket);
    });
    upstream.on("response", (upstreamResponse) => {
      const responseHeaders: string[] = [];
      for (let index = 0; index < upstreamResponse.rawHeaders.length; index += 2) {
        responseHeaders.push(`${upstreamResponse.rawHeaders[index]}: ${upstreamResponse.rawHeaders[index + 1]}`);
      }
      clientSocket.write([
        `HTTP/1.1 ${upstreamResponse.statusCode ?? 502} ${upstreamResponse.statusMessage ?? "Bad Gateway"}`,
        ...responseHeaders,
        "\r\n",
      ].join("\r\n"));
      upstreamResponse.pipe(clientSocket);
    });
    upstream.on("error", () => clientSocket.destroy());
    upstream.end();
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
  const address = server.address();
  if (!address || typeof address === "string") {
    server.close();
    throw new Error("Synthetic Access proxy did not acquire a TCP port.");
  }
  return {
    origin: `http://127.0.0.1:${address.port}`,
    close: () => new Promise<void>((resolve) => {
      for (const socket of sockets) socket.destroy();
      server.close(() => resolve());
    }),
  };
}
