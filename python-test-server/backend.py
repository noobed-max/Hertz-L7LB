"""
Multi-instance backend test server for Hertz-L7LB.

Usage:
    python backend.py 8080
    python backend.py 8081
    python backend.py 8082

Each instance responds with its port number for easy verification
of load balancing distribution.
"""

import argparse
import json
import time
from http.server import BaseHTTPRequestHandler, HTTPServer


class BackendHandler(BaseHTTPRequestHandler):
    """Handles HTTP requests and responds with backend identity."""

    server_port = 8080  # Will be set by main()

    def do_GET(self):
        if self.path == "/health":
            self._send_json(200, {"status": "healthy", "port": self.server_port})
        elif self.path.startswith("/slow"):
            # Simulate a slow endpoint (for testing peak_ewma)
            time.sleep(0.5)
            self._send_json(200, {"message": "slow response", "port": self.server_port})
        elif self.path.startswith("/error"):
            # Simulate a server error (for testing circuit breaker)
            self._send_json(500, {"error": "internal server error", "port": self.server_port})
        else:
            self._send_json(200, {
                "message": f"Hello from backend on port {self.server_port}",
                "path": self.path,
                "method": "GET",
                "port": self.server_port,
                "timestamp": time.time(),
            })

    def do_POST(self):
        content_length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(content_length) if content_length > 0 else b""

        self._send_json(200, {
            "message": f"POST received on port {self.server_port}",
            "path": self.path,
            "method": "POST",
            "body_size": len(body),
            "port": self.server_port,
            "timestamp": time.time(),
        })

    def do_PUT(self):
        self.do_POST()

    def do_DELETE(self):
        self._send_json(200, {
            "message": f"DELETE on port {self.server_port}",
            "path": self.path,
            "port": self.server_port,
        })

    def _send_json(self, status: int, data: dict):
        body = json.dumps(data, indent=2).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Backend-Port", str(self.server_port))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        """Suppress default logging for clean output."""
        pass


def main():
    parser = argparse.ArgumentParser(description="Hertz-L7LB test backend server")
    parser.add_argument("port", type=int, nargs="?", default=8080, help="Port to listen on")
    args = parser.parse_args()

    BackendHandler.server_port = args.port

    server = HTTPServer(("127.0.0.1", args.port), BackendHandler)
    print(f"🟢 Backend server started on http://127.0.0.1:{args.port}")
    print(f"   Health endpoint: http://127.0.0.1:{args.port}/health")
    print(f"   Slow endpoint:   http://127.0.0.1:{args.port}/slow")
    print(f"   Error endpoint:  http://127.0.0.1:{args.port}/error")

    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    server.server_close()
    print(f"\n🔴 Backend server on port {args.port} stopped")


if __name__ == "__main__":
    main()