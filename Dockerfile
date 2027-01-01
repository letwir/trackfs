# Build only FLAC once; application edits reuse this cached layer.
FROM python:3.13-alpine AS flac-builder
ARG FLAC_VERSION=1.5.0
COPY docker/build-flac.sh /tmp/build-flac.sh
RUN sh /tmp/build-flac.sh "$FLAC_VERSION"

# Compilers and Python build dependencies never enter the runtime image.
FROM python:3.13-alpine AS app-builder
RUN apk add --no-cache build-base linux-headers cargo rust
WORKDIR /app
COPY pyproject.toml setup.py VERSION README.md LICENSE.md MANIFEST.in Cargo.toml Cargo.lock ./
COPY src ./src
COPY trackfs ./trackfs
RUN python -m venv /opt/venv \
    && /opt/venv/bin/python -m pip install --no-cache-dir . \
    && test -x /opt/venv/bin/trackfs \
    && test -x /opt/venv/bin/trackfs-plan \
    && /opt/venv/bin/python -m pip uninstall -y pip setuptools

FROM python:3.13-alpine AS runtime
RUN apk add --no-cache fuse fuse3 libogg libstdc++ \
    && printf '\nuser_allow_other\n' >> /etc/fuse.conf \
    && chmod 666 /etc/passwd
ENV PATH="/opt/venv/bin:${PATH}" \
    FUSE_LIBRARY_PATH=/usr/lib/libfuse.so.2
COPY --from=flac-builder /usr/local/bin/flac /usr/local/bin/metaflac /usr/local/bin/
COPY --from=app-builder /opt/venv /opt/venv

VOLUME ["/src", "/dst"]
COPY launcher.sh /usr/local/bin/launcher.sh
RUN chmod 555 /usr/local/bin/launcher.sh
ENTRYPOINT ["/usr/local/bin/launcher.sh"]
CMD ["-t", "256", "/src", "/dst"]
