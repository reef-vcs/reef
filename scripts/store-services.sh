#!/usr/bin/env bash
# The services the store's tests need: Postgres and an S3 server with one bucket.
#
#   scripts/store-services.sh up             # two containers
#   scripts/store-services.sh up --native    # two local processes, no container runtime
#   scripts/store-services.sh down
#
# `up` writes target/store-services.env (KEY=VALUE lines) for the tests. `set -a && .
# target/store-services.env && set +a` exports them, and CI appends the file to $GITHUB_ENV.
# Without them the tests skip. Ports are free ones on 127.0.0.1, so it never meets a Postgres or
# an S3 server already running.
#
# --native runs Postgres 16 or later from $PG_BIN (or `pg_config --bindir`) on a Unix socket in a
# temporary directory, with no TCP port, and the S3 server's release binary, checked against its
# published SHA-256.
#
# The S3 server is versitygw, chosen for tests and CI only.
set -euo pipefail

cd "$(dirname "$0")/.."

# Index digests of postgres:17 and versity/versitygw:v1.12.0.
postgres_image=postgres:17@sha256:00bac32e99d4924150fa2a55aa5ae7ef0cea493b04f9484af55219ca20152a57
s3_image=versity/versitygw:v1.12.0@sha256:6c597c8e9f7aa4ea25ebc1c414349949d1b385a08eac84705e1ec2a876bb8158
s3_version=1.12.0

state=target/store-services
env_file=target/store-services.env
bucket=reef-store-test
# A container's name carries its checkout, so two checkouts do not remove each other's.
checkout=$(printf %s "$PWD" | cksum | cut -d' ' -f1)
pg_container=reef-store-pg-$checkout
s3_container=reef-store-s3-$checkout

die() {
    echo "store-services: $*" >&2
    exit 1
}

free_ports() {
    python3 -I -c '
import socket, sys
socks = [socket.socket() for _ in range(int(sys.argv[1]))]
for s in socks:
    s.bind(("127.0.0.1", 0))
print(*(s.getsockname()[1] for s in socks))' "$1"
}

random_hex() {
    od -An -N16 -tx1 /dev/urandom | tr -d ' \n'
}

# wait_for WHAT COMMAND...: up to 60 s.
wait_for() {
    local what=$1
    shift
    for _ in $(seq 120); do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 0.5
    done
    die "$what did not become ready in 60 s"
}

# The store's client has no CreateBucket: the operator makes the bucket.
create_bucket() {
    curl -fsS -X PUT --aws-sigv4 aws:amz:us-east-1:s3 --user "$1:$2" "$3/$bucket" >/dev/null
}

s3_env() {
    echo "REEF_STORE_TEST_S3_ENDPOINT=$1"
    echo "REEF_STORE_TEST_S3_BUCKET=$bucket"
    echo "REEF_STORE_TEST_S3_ACCESS_KEY=$2"
    echo "REEF_STORE_TEST_S3_SECRET_KEY=$3"
}

up_containers() {
    local pg pg_backup s3 password key secret
    read -r pg pg_backup s3 <<<"$(free_ports 3)"
    password=$(random_hex)
    key=$(random_hex)
    secret=$(random_hex)
    docker run -d --name "$pg_container" -e POSTGRES_PASSWORD="$password" \
        -p "127.0.0.1:$pg:5432" -p "127.0.0.1:$pg_backup:5433" \
        "$postgres_image" -c max_connections=400 >/dev/null
    docker run -d --name "$s3_container" -v /data \
        -e ROOT_ACCESS_KEY="$key" -e ROOT_SECRET_KEY="$secret" \
        -p "127.0.0.1:$s3:7070" "$s3_image" --health /health --keep-alive posix /data >/dev/null
    # Over TCP: the server that initializes the database listens on its socket alone.
    wait_for Postgres docker exec "$pg_container" pg_isready -h 127.0.0.1 -U postgres
    wait_for "the S3 server" curl -fsS "http://127.0.0.1:$s3/health"
    create_bucket "$key" "$secret" "http://127.0.0.1:$s3"
    {
        echo "REEF_STORE_TEST_DATABASE_URL=postgresql://postgres:$password@127.0.0.1:$pg/postgres"
        s3_env "http://127.0.0.1:$s3" "$key" "$secret"
        echo "REEF_STORE_TEST_PG_CONTAINER=$pg_container"
        echo "REEF_STORE_TEST_PG_BACKUP_URL=postgresql://postgres:$password@127.0.0.1:$pg_backup/postgres"
    } >"$env_file"
}

# verified SUM FILE: FILE is there, with that SHA-256.
verified() {
    [[ -f $2 ]] && echo "$1  $2" | shasum -a 256 -c - >/dev/null 2>&1
}

# The release binary for this machine, unpacked into the directory $1 from an archive that is
# checked on every use: a new version or pin fetches its own, and a changed file is not run.
unpack_s3_server() {
    local into=$1 platform sum archive
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) platform=Darwin_arm64 sum=82ac17ed41ab90feff4faf02c4e97ed9ef6bbfa5f20575171376deb54b40f6b3 ;;
        Darwin-x86_64) platform=Darwin_x86_64 sum=89f9e40c397aeeff7d83d9452782a42078210df14d29cd00b1d85144eff5aa9a ;;
        Linux-aarch64) platform=Linux_arm64 sum=3d7f2cf798db0d50029af945a713cf0377b67a50d314b0ad3f4b0fe47970d7b6 ;;
        Linux-x86_64) platform=Linux_x86_64 sum=15b44981a0e50e3c96eaa44c416b396a12122fe3f625e71f2db1c26cf36d508e ;;
        *) die "no S3 server binary is pinned for $(uname -s) $(uname -m)" ;;
    esac
    archive=versitygw_v${s3_version}_$platform
    if ! verified "$sum" "$state/$archive.tar.gz"; then
        curl -fsSL -o "$state/$archive.tar.gz" \
            "https://github.com/versity/versitygw/releases/download/v$s3_version/$archive.tar.gz"
        verified "$sum" "$state/$archive.tar.gz" ||
            die "$archive.tar.gz does not match its pinned SHA-256"
    fi
    tar -xzf "$state/$archive.tar.gz" -C "$into" "$archive/versitygw"
    mv "$into/$archive/versitygw" "$into/versitygw"
    rmdir "$into/$archive"
}

up_native() {
    local pg_bin=${PG_BIN:-} version dir s3 pg_port key secret
    if [[ -z $pg_bin ]] && command -v pg_config >/dev/null; then
        pg_bin=$(pg_config --bindir)
    fi
    [[ -x "$pg_bin/initdb" ]] || die "set PG_BIN to a directory holding initdb and pg_ctl"
    version=$("$pg_bin/initdb" --version | sed -E 's/.* ([0-9]+).*/\1/')
    ((version >= 16)) || die "Postgres $version is too old; the store needs 16 or later"

    # Under /tmp, not $TMPDIR: a Unix socket's path has about 100 bytes to fit in.
    dir=$(mktemp -d /tmp/reef-store.XXXXXX)
    echo "$dir" >"$state/native-dir"
    unpack_s3_server "$dir"
    read -r s3 pg_port <<<"$(free_ports 2)"
    key=$(random_hex)
    secret=$(random_hex)

    # The port only names the socket file, as nothing listens on TCP; the directory is this
    # user's alone, so `trust` lets in no one else.
    "$pg_bin/initdb" -D "$dir/pg" -U postgres --auth=trust >"$dir/initdb.log"
    "$pg_bin/pg_ctl" -D "$dir/pg" -l "$dir/postgres.log" -w start \
        -o "-c listen_addresses='' -c unix_socket_directories='$dir' -c port=$pg_port -c max_connections=400" \
        >/dev/null

    mkdir "$dir/s3"
    ROOT_ACCESS_KEY=$key ROOT_SECRET_KEY=$secret nohup "$dir/versitygw" \
        --port "127.0.0.1:$s3" --health /health --keep-alive --quiet posix "$dir/s3" \
        >"$dir/s3.log" 2>&1 &
    echo $! >"$state/s3-pid"
    wait_for "the S3 server" curl -fsS "http://127.0.0.1:$s3/health"
    create_bucket "$key" "$secret" "http://127.0.0.1:$s3"
    {
        echo "REEF_STORE_TEST_DATABASE_URL=postgresql://postgres@${dir//\//%2F}:$pg_port/postgres"
        s3_env "http://127.0.0.1:$s3" "$key" "$secret"
    } >"$env_file"
}

# Both ways of reading the env file must give the same values, and $GITHUB_ENV takes quotes as
# part of a value: so no value may need quoting.
check_env_file() {
    ! grep -qvE '^[A-Z0-9_]+=[A-Za-z0-9_./:@%-]*$' "$env_file" ||
        die "a value in $env_file needs quoting"
}

# runs_with PID TEXT: the process has TEXT in its command line. A recorded id may be another
# process's by now.
runs_with() {
    [[ "$(ps -ww -p "$1" -o command= 2>/dev/null) " == *"$2"* ]]
}

down() {
    local dir='' pid
    if [[ -f $state/native-dir ]]; then
        dir=$(<"$state/native-dir")
        [[ $dir == /tmp/reef-store.* ]] || die "unexpected directory in $state/native-dir: $dir"
    fi
    if [[ -f $state/s3-pid ]]; then
        pid=$(<"$state/s3-pid")
        if [[ -n $dir ]] && runs_with "$pid" " posix $dir/s3 "; then
            kill "$pid"
        fi
        rm "$state/s3-pid"
    fi
    if [[ -n $dir ]]; then
        if [[ -f $dir/pg/postmaster.pid ]]; then
            pid=$(head -1 "$dir/pg/postmaster.pid")
            if runs_with "$pid" " -D $dir/pg "; then
                kill -INT "$pid"
                for _ in $(seq 100); do
                    [[ -f $dir/pg/postmaster.pid ]] || break
                    sleep 0.1
                done
            fi
        fi
        rm -rf "$dir" "$state/native-dir"
    fi
    if command -v docker >/dev/null && docker info >/dev/null 2>&1; then
        # -v: the images' anonymous volumes go too.
        docker rm -f -v "$pg_container" "$s3_container" >/dev/null 2>&1 || true
    fi
    rm -f "$env_file"
}

case "${1:-} ${2:-}" in
    "up " | "up --native")
        mkdir -p "$state"
        # A failed `up` leaves its processes for `down` to remove.
        [[ ! -e $env_file && ! -e $state/native-dir ]] || die "already up; run '$0 down' first"
        if [[ ${2:-} == --native ]]; then up_native; else up_containers; fi
        check_env_file
        echo "store-services: up; the tests' variables are in $env_file"
        ;;
    "down ") down ;;
    *) die "usage: $0 up [--native] | down" ;;
esac
