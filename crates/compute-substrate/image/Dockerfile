# Build the ordinary sandbox image first; see ../README.md.
ARG BASE_IMAGE=bruh-sandbox:dev
FROM ${BASE_IMAGE}
USER root
RUN apt-get update && apt-get install -y --no-install-recommends tini libcap2-bin \
    && rm -rf /var/lib/apt/lists/* \
    && setcap cap_net_bind_service=ep /usr/local/bin/bruh-sandbox-guestd
USER 1000:1000
# Port 80 is Substrate's default actor ingress. Never bake tokens into this image.
EXPOSE 80
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/bruh-sandbox-guestd", "serve-http", "0.0.0.0:80"]
