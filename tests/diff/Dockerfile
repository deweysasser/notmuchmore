# notmuch to compare against. ubuntu:24.04 has 0.38.3, the version the spec
# observed; pass --build-arg BASE=debian:sid for the newest one.
ARG BASE=ubuntu:24.04
FROM ${BASE}
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends notmuch python3 locales \
 && rm -rf /var/lib/apt/lists/*
ENV LC_ALL=C.UTF-8 TZ=UTC
ENV NOTMUCH_REF=/usr/bin/notmuch
