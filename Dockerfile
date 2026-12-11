# Build the checkout being tested, not a moving third-party Git branch.
FROM python:3.13-alpine

ARG FLAC_VERSION=1.5.0
COPY docker/build-flac.sh /tmp/build-flac.sh
RUN sh /tmp/build-flac.sh "$FLAC_VERSION" && rm /tmp/build-flac.sh

COPY . /tmp/trackfs
RUN apk add --no-cache --virtual .python-build-deps build-base linux-headers \
    && python -m pip install --no-cache-dir /tmp/trackfs \
    && apk del .python-build-deps \
    && rm -rf /tmp/trackfs

ENV FUSE_LIBRARY_PATH=/usr/lib/libfuse.so.2
RUN printf '\nuser_allow_other\n' >> /etc/fuse.conf \
    && chmod 666 /etc/passwd

VOLUME ["/src", "/dst"]
COPY launcher.sh /usr/local/bin/launcher.sh
RUN chmod 555 /usr/local/bin/launcher.sh
ENTRYPOINT ["/usr/local/bin/launcher.sh"]
CMD ["-t", "256", "/src", "/dst"]
