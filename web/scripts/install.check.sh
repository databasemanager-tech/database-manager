#!/bin/sh
# Runs static/install.sh against a stand-in `docker`: bad input is refused before docker is
# touched, good input starts the container with the tokens passed by name.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cat > "$work/bin/docker" <<'EOF'
#!/bin/sh
echo "$*" >> "$STUBLOG"
case $1 in
  volume) exit 1 ;;
  inspect) echo true ;;
  pull) case $* in *:9.9.9) exit 1 ;; esac ;;
  logs) echo "INFO dbm_agent: agent key fingerprint 9e4f:4529:ea33:8c88" ;;
esac
EOF
printf '#!/bin/sh\necho Linux\n' > "$work/bin/uname"
chmod +x "$work/bin/docker" "$work/bin/uname"

token=$(printf 'a%.0s' $(seq 1 64))
fp=9e4f:4529:ea33:8c88
run() { STUBLOG="$work/log" PATH="$work/bin:$PATH" env "$@" sh "$here/../static/install.sh" >"$work/out" 2>&1; }

fail() { echo "FAIL: $1"; cat "$work/out"; exit 1; }

# Refused, and docker never ran.
for bad in \
  "DBM_SERVER_URL=http://remote.example.com DBM_ENROLL_TOKEN=$token" \
  "DBM_SERVER_URL=https://x.example.com/;id DBM_ENROLL_TOKEN=$token" \
  "DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN=abc" \
  "DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN=$token DBM_RELINK_TOKEN=$token" \
  "DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN=$token DBM_AGENT_NAME=a;b" \
  "DBM_SERVER_URL=https://x.example.com"; do
  : > "$work/log"
  # shellcheck disable=SC2086
  if run $bad DBM_SERVER_FINGERPRINT=$fp; then fail "accepted: $bad"; fi
  [ ! -s "$work/log" ] || fail "docker ran for: $bad"
done
# A missing fingerprint is refused too.
if run DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN="$token"; then fail "no fingerprint"; fi

# Accepted.
: > "$work/log"
run DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN="$token" DBM_SERVER_FINGERPRINT=$fp || fail "good input refused"
grep -q "^run -d --name dbm-agent .*--network host" "$work/log" || fail "no docker run"
! grep -q "$token" "$work/log" || fail "token on the docker command line"
grep -q "$fp" "$work/out" || fail "fingerprint not shown"

# A version pins the image; one that is not published falls back to latest.
: > "$work/log"
run DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN="$token" DBM_SERVER_FINGERPRINT=$fp DBM_AGENT_VERSION=1.2.3 || fail "pinned version refused"
grep -q "database-manager-agent:1.2.3$" "$work/log" || fail "version not used"
: > "$work/log"
run DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN="$token" DBM_SERVER_FINGERPRINT=$fp DBM_AGENT_VERSION=9.9.9 || fail "no fallback"
grep -q "pull -q ghcr.io/databasemanager-tech/database-manager-agent:latest" "$work/log" || fail "latest not pulled"
grep -q "run -d .*database-manager-agent:latest" "$work/log" || fail "latest not run"
# A bad version never reaches docker.
: > "$work/log"
if run DBM_SERVER_URL=https://x.example.com DBM_ENROLL_TOKEN="$token" DBM_SERVER_FINGERPRINT=$fp "DBM_AGENT_VERSION=1;id"; then fail "bad version accepted"; fi
[ ! -s "$work/log" ] || fail "docker ran for a bad version"
echo "install.sh ok"
