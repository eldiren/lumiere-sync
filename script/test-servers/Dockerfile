# Real servers to test against (docs/TESTING.md). Not for anything else: the passwords are public.
FROM golang:1.25-bookworm AS minio-build
# MinIO publishes no binaries or images any more, so the last release is built from its source.
RUN git clone -q --depth 1 --branch RELEASE.2025-10-15T17-29-55Z https://github.com/minio/minio /src
WORKDIR /src
RUN CGO_ENABLED=0 go build -trimpath -ldflags "-s -w" -o /minio .

FROM debian:bookworm-slim AS minio
COPY --from=minio-build /minio /usr/local/bin/minio
CMD ["minio", "server", "/data", "--address", ":9000"]

FROM debian:bookworm-slim AS base
RUN useradd -m -u 1000 -s /bin/bash tester && echo 'tester:s3cret-pass' | chpasswd && install -d -o tester /data
COPY start.sh /start.sh
RUN sed -i 's/\r$//' /start.sh && chmod +x /start.sh
ENTRYPOINT ["/start.sh"]

# One image each: Debian's FTP server packages exclude one another.
FROM base AS openssh
RUN apt-get update && apt-get install -y --no-install-recommends openssh-server openssl && mkdir -p /run/sshd
FROM base AS vsftpd
RUN apt-get update && apt-get install -y --no-install-recommends vsftpd && mkdir -p /run/vsftpd/empty
FROM base AS proftpd
RUN apt-get update && apt-get install -y --no-install-recommends proftpd-core proftpd-mod-crypto && mkdir -p /run/proftpd
FROM base AS pure-ftpd
RUN apt-get update && apt-get install -y --no-install-recommends pure-ftpd
