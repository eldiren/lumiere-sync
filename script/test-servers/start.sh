#!/bin/bash
# start.sh <server>: run one server in the foreground. /keys is shared between the containers
# and holds the throwaway CA, the server certificate, and the SSH host and user keys.
set -euo pipefail
tls() {
  # The files are made by the "keys" service, which has finished before the others start.
  install -m 600 /keys/server.pem /etc/server.pem
}
common_vsftpd='listen=YES
listen_ipv6=NO
background=NO
anonymous_enable=NO
local_enable=YES
write_enable=YES
local_umask=022
local_root=/data
utf8_filesystem=YES
seccomp_sandbox=NO
pasv_address=127.0.0.1'
case "$1" in
keys)
  cd /keys
  [ -f ca.pem ] && [ -f server.pem ] && exit 0
  openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=Lumiere Sync test CA" -keyout ca.key -out ca.pem \
    -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout server.key -out server.csr
  printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' > ext
  openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3650 -extfile ext -out server.crt
  cat server.key server.crt > server.pem
  ssh-keygen -q -t ed25519 -N '' -f host_ed25519
  ssh-keygen -q -t rsa -b 3072 -N '' -f host_rsa
  ssh-keygen -q -t ed25519 -N '' -C test -f user_ed25519
  ssh-keygen -q -t rsa -b 3072 -N 'key-pass' -C test -f user_rsa_encrypted
  { for k in host_ed25519 host_rsa; do echo "[127.0.0.1]:2222 $(cut -d' ' -f1,2 $k.pub)"; done; } > known_hosts
  ;;
openssh)
  install -m 600 /keys/host_ed25519 /keys/host_rsa /etc/ssh/
  install -d -m 700 -o tester -g tester /home/tester/.ssh
  cat /keys/user_*.pub > /home/tester/.ssh/authorized_keys
  chown tester: /home/tester/.ssh/authorized_keys && chmod 600 /home/tester/.ssh/authorized_keys
  cat > /etc/ssh/sshd_config <<C
HostKey /etc/ssh/host_ed25519
HostKey /etc/ssh/host_rsa
UsePAM yes
PasswordAuthentication yes
KbdInteractiveAuthentication yes
Subsystem sftp internal-sftp
C
  exec /usr/sbin/sshd -D -e ;;
vsftpd)
  tls
  printf '%s\n' "$common_vsftpd" 'listen_port=2121' 'pasv_min_port=21210' 'pasv_max_port=21229' 'mdtm_write=YES' \
    'ssl_enable=YES' 'force_local_logins_ssl=NO' 'force_local_data_ssl=NO' \
    'rsa_cert_file=/etc/server.pem' 'rsa_private_key_file=/etc/server.pem' > /etc/vsftpd.conf
  exec vsftpd /etc/vsftpd.conf ;;
vsftpd-implicit)
  tls
  printf '%s\n' "$common_vsftpd" 'listen_port=2990' 'pasv_min_port=21230' 'pasv_max_port=21249' \
    'ssl_enable=YES' 'implicit_ssl=YES' 'rsa_cert_file=/etc/server.pem' 'rsa_private_key_file=/etc/server.pem' \
    > /etc/vsftpd.conf
  exec vsftpd /etc/vsftpd.conf ;;
proftpd | proftpd-tls13)
  tls
  # Session reuse is left required, which is the default and a common cause of trouble.
  cat > /etc/proftpd.conf <<C
LoadModule mod_tls.c
ServerName "test"
ServerType standalone
Port 2122
UseIPv6 off
UseReverseDNS off
User proftpd
Group nogroup
AuthOrder mod_auth_unix.c
DefaultRoot /data
DefaultChdir /data
AllowOverwrite on
AllowStoreRestart on
MasqueradeAddress 127.0.0.1
PassivePorts 21250 21269
TLSEngine on
TLSRequired off
TLSRSACertificateFile /keys/server.crt
TLSRSACertificateKeyFile /etc/server.pem
TLSProtocol TLSv1.2 TLSv1.3
C
  # A server for TLS 1.3 only; it has to do without session reuse.
  [ "$1" = proftpd ] || sed -i -e 's/^TLSProtocol.*/TLSProtocol TLSv1.3\nTLSOptions NoSessionReuseRequired/' \
    -e 's/^Port .*/Port 2124/' -e 's/^PassivePorts.*/PassivePorts 21290 21309/' /etc/proftpd.conf
  exec proftpd -n -c /etc/proftpd.conf ;;
pure-ftpd)
  mkdir -p /etc/ssl/private && install -m 600 /keys/server.pem /etc/ssl/private/pure-ftpd.pem
  usermod -d /data tester
  exec pure-ftpd -S 2123 -l unix -A -E -j -Y 1 -P 127.0.0.1 -p 21270:21289 -C 50 -c 50 -H ;;
*) echo "unknown server: $1" >&2; exit 2 ;;
esac
