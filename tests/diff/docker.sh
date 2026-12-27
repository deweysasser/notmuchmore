#!/bin/sh
# Runs the differential tests against the notmuch of a container, so notmuch
# need not be installed here. The binary is built here and must run there:
# the default image, Debian forky with notmuch 0.40, has a newer glibc than
# Ubuntu 24.04.
#
#     tests/diff/docker.sh [--base IMAGE] [run.py arguments]
#
# --base debian:sid compares with the newest packaged notmuch.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
base=debian:forky
if [ "${1:-}" = --base ]; then base=$2; shift 2; fi
image=notmuchmore-diff:$(echo "$base" | tr ':/' '--')

cargo build --locked --release --quiet --manifest-path "$root/Cargo.toml" --bin notmuchmore --example when
docker build --quiet --build-arg BASE="$base" -t "$image" "$root/tests/diff" >/dev/null

docker run --rm -i --user "$(id -u):$(id -g)" -e HOME=/tmp -e NMDIFF_NO_BUILD=1 \
    -v "$root:/src:ro" -w /src "$image" sh -eu -s -- "$@" <<'INSIDE'
notmuch --version
python3 tests/diff/run.py "$@"
python3 tests/diff/idfuzz.py /usr/bin/notmuch /src/target/release/notmuchmore /tmp/idfuzz 1
mkdir -p /tmp/datefuzz/mail
printf '[database]\npath=/tmp/datefuzz/mail\n' > /tmp/datefuzz/config
NOTMUCH_CONFIG=/tmp/datefuzz/config notmuch new --quiet
python3 tests/diff/datefuzz.py /usr/bin/notmuch /src/target/release/examples/when /tmp/datefuzz/config 1
INSIDE
