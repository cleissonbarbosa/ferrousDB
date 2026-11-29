# The GUI is linked to the C library of the machine that builds it, and does not
# run where that library is older. AlmaLinux 9 has glibc 2.34, which is older
# than the one in Debian 12, Ubuntu 22.04 and RHEL 9. Rust comes from the host.
FROM almalinux:9@sha256:02df05719ef287ebd0df0a1eedb9172a00bd70703aed7b25660e426b8e0d6047
RUN dnf install --assumeyes --setopt=install_weak_deps=False gcc && dnf clean all
