FROM ubuntu:24.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends ca-certificates iproute2 iputils-ping procps socat python3 xvfb openbox x11-apps xterm xfonts-base fonts-dejavu-core >/dev/null
COPY roomlerd.deb /tmp/roomlerd.deb
RUN DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends /tmp/roomlerd.deb >/tmp/apt.log 2>&1 || (tail -20 /tmp/apt.log; exit 1)
RUN roomlerd --version
COPY flow.py /opt/flow.py
CMD ["sleep", "infinity"]
