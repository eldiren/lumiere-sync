# RPM spec for Lumiere Sync. It packages files that script/bundle-linux.sh has
# already built and laid out; it does not compile anything. The script passes:
#   lsync_version  package version (from Cargo.toml)
#   lsync_tree     directory holding the staged /usr tree

%global debug_package %{nil}
%global _build_id_links none
# The binaries are already stripped by cargo and go; leave them alone.
%global __strip /bin/true

Name:           lumiere-sync
Version:        %{lsync_version}
Release:        1
Summary:        Transfer and synchronize files with remote storage
License:        GPL-3.0-only
Recommends:     vulkan-loader

%description
Lumiere Sync is a file manager for remote storage. It browses, transfers
and synchronizes files between local folders, SFTP, FTP, S3, Storj and
HTTP servers, and accelerates downloads by fetching them in segments.

This package contains the desktop application (lumiere-sync), the command
line tool (lsync) and the native-messaging host for the browser extension.

%install
mkdir -p %{buildroot}
cp -a %{lsync_tree}/. %{buildroot}/

%files
%license /usr/share/doc/lumiere-sync/LICENSE
%doc /usr/share/doc/lumiere-sync/THIRD-PARTY-NOTICES.txt
/usr/bin/lumiere-sync
/usr/bin/lsync
/usr/lib/lumiere-sync
/usr/share/lumiere-sync
/usr/share/applications/app.lumiere_sync.LumiereSync.desktop
/usr/share/metainfo/app.lumiere_sync.LumiereSync.metainfo.xml
/usr/share/icons/hicolor/*/apps/app.lumiere_sync.LumiereSync.*

# Register the browser native-messaging host for the user who ran the
# installation (spec PKG-12). $1 is 1 on first install. Never fails.
%post
if [ "$1" -eq 1 ]; then
    user=""
    if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
        user=$SUDO_USER
    elif [ -n "${PKEXEC_UID:-}" ] && [ "$PKEXEC_UID" != "0" ]; then
        user=$(getent passwd "$PKEXEC_UID" | cut -d: -f1)
    fi
    if [ -n "$user" ] && command -v runuser >/dev/null 2>&1; then
        runuser -u "$user" -- /usr/bin/lsync extension register || :
    else
        echo "lumiere-sync: to connect the browser extension, each user runs: lsync extension register"
    fi
fi
exit 0

# $1 is 0 on removal (not on upgrade).
%preun
if [ "$1" -eq 0 ]; then
    user=""
    if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
        user=$SUDO_USER
    elif [ -n "${PKEXEC_UID:-}" ] && [ "$PKEXEC_UID" != "0" ]; then
        user=$(getent passwd "$PKEXEC_UID" | cut -d: -f1)
    fi
    if [ -n "$user" ] && command -v runuser >/dev/null 2>&1; then
        runuser -u "$user" -- /usr/bin/lsync extension unregister || :
    fi
fi
exit 0
