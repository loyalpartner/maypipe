# Build from the repository root: docker build -f crates/maypipe-web/docker/Dockerfile -t
# maypipe-web .
# Run: docker run --rm -p 127.0.0.1:8080:8080 maypipe-web
# Traffic is not encrypted. To reach it from other machines, put it behind an HTTPS reverse proxy;
# do not expose the port directly.
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
COPY --from=node:24-trixie-slim /usr/local /usr/local
RUN cargo build --release --locked -p maypipe-web

FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      waypipe foot gnome-text-editor dbus tini ca-certificates procps \
      fonts-noto-cjk fonts-dejavu-core adwaita-icon-theme \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --shell /bin/bash web \
 && install -d -o web -g web -m 700 /run/web
COPY --from=build /src/target/release/maypipe-web /usr/local/bin/maypipe-web
USER web
WORKDIR /home/web
ENV XDG_RUNTIME_DIR=/run/web LANG=C.UTF-8 SHELL=/bin/bash
EXPOSE 8080
ENTRYPOINT ["tini", "-g", "--", "maypipe-web", "--listen", "0.0.0.0:8080"]
CMD ["dbus-run-session", "--", "foot"]
