# notmuch to compare against: debian:forky has 0.40, the version we follow.
ARG BASE=debian:forky
FROM ${BASE}
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends notmuch python3 locales \
 && rm -rf /var/lib/apt/lists/*
ENV LC_ALL=C.UTF-8 TZ=UTC
ENV NOTMUCH_REF=/usr/bin/notmuch
