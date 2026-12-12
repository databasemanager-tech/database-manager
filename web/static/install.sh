#!/bin/sh
# Installs the KeepProven agent as a Docker container on this Linux host.
# The Agents page shows the command with your values filled in:
#   curl -fsSL https://<server>/install.sh | DBM_SERVER_URL=... DBM_ENROLL_TOKEN=... DBM_SERVER_FINGERPRINT=... sh
# Optional: DBM_AGENT_NAME (container and volume prefix, default dbm-agent),
#           DBM_AGENT_VERSION (image tag matching the server, falls back to latest if that tag
#           is not published), DBM_AGENT_IMAGE, DBM_RELINK_TOKEN (instead of DBM_ENROLL_TOKEN).
set -eu

die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

server=${DBM_SERVER_URL:-}
fingerprint=${DBM_SERVER_FINGERPRINT:-}
enroll=${DBM_ENROLL_TOKEN:-}
relink=${DBM_RELINK_TOKEN:-}
name=${DBM_AGENT_NAME:-dbm-agent}
version=${DBM_AGENT_VERSION:-}
image=${DBM_AGENT_IMAGE:-ghcr.io/databasemanager-tech/database-manager-agent:${version:-latest}}

# Everything below ends up in a docker command line: check it first.
is_hex64() { [ "${#1}" -eq 64 ] && case $1 in *[!0-9a-f]*) return 1 ;; esac; }
case $server in
  https://?* | http://localhost | http://localhost:* | http://127.0.0.1 | http://127.0.0.1:*) ;;
  *) die "DBM_SERVER_URL must be an https:// address" ;;
esac
case $server in *[!A-Za-z0-9.:/_-]*) die "DBM_SERVER_URL has unexpected characters" ;; esac
case $fingerprint in '' | *[!0-9a-fA-F:]*) die "DBM_SERVER_FINGERPRINT is missing or malformed" ;; esac
case $name in '' | *[!A-Za-z0-9_.-]*) die "DBM_AGENT_NAME may only use letters, digits, . _ -" ;; esac
case $version in *[!A-Za-z0-9._-]*) die "DBM_AGENT_VERSION has unexpected characters" ;; esac
case $image in '' | *[!A-Za-z0-9./:@_-]*) die "DBM_AGENT_IMAGE has unexpected characters" ;; esac
if [ -n "$enroll" ] && [ -z "$relink" ]; then
  is_hex64 "$enroll" || die "DBM_ENROLL_TOKEN must be 64 hex characters"
elif [ -n "$relink" ] && [ -z "$enroll" ]; then
  is_hex64 "$relink" || die "DBM_RELINK_TOKEN must be 64 hex characters"
else
  die "set exactly one of DBM_ENROLL_TOKEN and DBM_RELINK_TOKEN"
fi

[ "$(uname -s)" = Linux ] || die "this installer supports Linux only"
command -v docker >/dev/null 2>&1 || die "Docker is not installed (https://docs.docker.com/engine/install/)"
docker info >/dev/null 2>&1 || die "cannot reach Docker: run this as root or add your user to the docker group"

if docker volume inspect "$name-data" >/dev/null 2>&1; then
  echo "Found $name-data: the agent keeps its existing identity and ignores a new enrollment token."
fi

echo "Pulling $image"
if ! docker pull -q "$image" >/dev/null 2>&1; then
  # A version the registry does not have yet (no release for this server): use latest.
  if [ -n "$version" ] && [ -z "${DBM_AGENT_IMAGE:-}" ]; then
    image=ghcr.io/databasemanager-tech/database-manager-agent:latest
    echo "Image for version $version not found, pulling $image instead"
    docker pull -q "$image" >/dev/null
  else
    die "could not pull $image"
  fi
fi
docker rm -f "$name" >/dev/null 2>&1 || true

# The agent shares the host network, so it reaches databases the way this host does.
# The tokens are passed by name, so they never appear in the process list.
export DBM_SERVER_URL="$server" DBM_SERVER_FINGERPRINT="$fingerprint" DBM_ENROLL_TOKEN="$enroll" DBM_RELINK_TOKEN="$relink"
docker run -d --name "$name" --restart unless-stopped --network host \
  -v "$name-data:/data" -v "$name-sqlite:/sqlite" -v "$name-pgdata:/pgdata" \
  -e DBM_SERVER_URL -e DBM_SERVER_FINGERPRINT -e DBM_ENROLL_TOKEN -e DBM_RELINK_TOKEN \
  -e DBM_SQLITE_ROOT=/sqlite -e DBM_PGDATA_ROOT=/pgdata \
  "$image" >/dev/null

echo "Waiting for the agent to connect"
tries=0
while [ "$tries" -lt 30 ]; do
  if [ "$(docker inspect -f '{{.State.Running}}' "$name" 2>/dev/null)" != true ]; then
    docker logs --tail 20 "$name" >&2 || true
    die "the agent stopped; see the log above"
  fi
  line=$(docker logs "$name" 2>&1 | grep 'agent key fingerprint' | tail -n 1 || true)
  if [ -n "$line" ]; then
    echo "Connected. Compare this key fingerprint with the Agents page:"
    echo "  ${line##* }"
    echo "Log: docker logs -f $name"
    exit 0
  fi
  tries=$((tries + 1))
  sleep 1
done
docker logs --tail 20 "$name" >&2 || true
die "the agent did not connect within 30 seconds; see the log above"
