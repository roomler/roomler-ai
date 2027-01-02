FROM ubuntu:24.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends systemd systemd-sysv dbus jq python3 curl openssl iproute2 iptables nftables iputils-ping procps init-system-helpers sudo ca-certificates >/dev/null
RUN systemctl mask systemd-sysctl.service systemd-udevd.service systemd-udev-trigger.service systemd-modules-load.service systemd-logind.service systemd-resolved.service systemd-timesyncd.service systemd-networkd.service getty.target console-getty.service sys-kernel-debug.mount sys-kernel-tracing.mount sys-kernel-config.mount dev-hugepages.mount dev-mqueue.mount apt-daily.timer apt-daily-upgrade.timer >/dev/null 2>&1
# Nothing may swap the program behind the lab's back: the updater's units are masked before the package comes.
RUN systemctl mask roomler-update.timer roomler-update.path roomler-update.service && mkdir -p /etc/roomler && touch /etc/roomler/disable-auto-update
COPY old.deb /root/old.deb
RUN DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends /root/old.deb >/root/apt.log 2>&1 || { tail -20 /root/apt.log; exit 1; }
RUN systemctl disable roomlerd >/dev/null 2>&1; cp /usr/bin/roomlerd /root/roomlerd-old; dpkg -l roomlerd | tail -1
COPY roomlerd-new /root/roomlerd-new
RUN chmod 755 /root/roomlerd-new; for p in old new; do ldd /root/roomlerd-$p | grep "not found" && exit 1; /root/roomlerd-$p --version || exit 1; done; :
COPY flow.py /root/flow.py
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
