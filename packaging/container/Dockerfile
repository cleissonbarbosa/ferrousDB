# The shell, for both platforms, from static binaries built before. The context
# is a folder with `amd64/ferrousdb`, `arm64/ferrousdb` and the licenses.
FROM scratch
ARG TARGETARCH
COPY --chmod=0755 ${TARGETARCH}/ferrousdb /usr/bin/ferrousdb
COPY --chmod=0644 LICENSE third-party-licenses.html /usr/share/doc/ferrousdb/
# The databases. Owned by the user below, so a new volume is too.
USER 65532:65532
WORKDIR /data
ENTRYPOINT ["/usr/bin/ferrousdb"]
