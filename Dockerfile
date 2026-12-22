# CI puts the released binaries in dist/<arch>/, so that the image and the
# packages contain exactly the same program.
FROM debian:bookworm-slim
ARG TARGETARCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 1000 --create-home whatsapp \
    && install -d -o whatsapp -g whatsapp -m 700 /data
COPY dist/${TARGETARCH}/whatsapp-mcp /usr/bin/whatsapp-mcp
COPY LICENSE /usr/share/doc/whatsapp-mcp-rust/copyright
USER whatsapp
ENV WHATSAPP_MCP_DIR=/data
VOLUME /data
ENTRYPOINT ["whatsapp-mcp"]
CMD ["serve"]
