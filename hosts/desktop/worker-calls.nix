# An nginx config that passes on Garimpo's worker calls and refuses all others.
# The server's port has no login: whoever reaches it can start runs and replace
# secrets. Worker calls need the worker's credential, or a pairing token.
{
  pkgs,
  socket,
  server,
}:
pkgs.writeText "garimpo-worker-calls.conf" ''
  daemon off;
  pid /dev/null;
  error_log stderr;
  events {}
  http {
    access_log off;
    client_body_temp_path /tmp/body;
    proxy_temp_path /tmp/proxy;
    fastcgi_temp_path /tmp/fastcgi;
    uwsgi_temp_path /tmp/uwsgi;
    scgi_temp_path /tmp/scgi;
    server {
      listen unix:${socket};
      http2 on;
      # Logs and artifacts are streams of any size, open for as long as a job.
      client_max_body_size 0;
      client_body_timeout 1h;
      location / { return 403; }
      location /garimpo.v1.WorkerService/ {
        grpc_pass grpc://${server};
        grpc_read_timeout 1h;
        grpc_send_timeout 1h;
        grpc_socket_keepalive on;
      }
    }
  }
''
