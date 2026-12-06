#!/bin/sh
# Runs the stacks of tests/stacks through systemd and Docker, as CI does:
# as root, with casebmc-server in /usr/sbin.
set -eu

T=$(cd "$(dirname "$0")" && pwd)/stacks
OUT=/tmp/casebmc-ci
rm -rf "$OUT"
mkdir -p "$OUT/www"
: >"$OUT/events"
echo old >"$OUT/www/index.html"

fail() {
    echo "FAILED: $*" >&2
    casebmc-server list >&2 || true
    cat "$OUT/events" >&2
    journalctl --no-pager -n 150 -u 'casebmc-server-*' >&2 || true
    exit 1
}

state() { casebmc-server _state "$1"; }

# wait_for NAME STATE SECONDS
wait_for() {
    i=0
    while [ "$(state "$1")" != "$2" ]; do
        i=$((i + 1))
        [ "$i" -le $(($3 * 4)) ] || fail "$1: no state $2 after $3 s (now $(state "$1"))"
        sleep 0.25
    done
    echo "$1: $2"
}

count() { grep -c "^$1\$" "$OUT/events" || true; }
containers() { docker ps -aq --filter "label=com.docker.compose.project=$1"; }

echo "== compose"
casebmc-server install demo --dir "$T/demo"
systemctl is-active --quiet casebmc-server-stack@demo.service || fail "demo is not active"
wait_for demo up 120
[ "$(count 'demo down')" = 1 ] || fail "on_down did not run once at start"
[ "$(count 'demo up')" = 1 ] || fail "on_up did not run"
[ "$(docker exec demo-app-1 printenv GREETING)" = hello ] || fail "before_start did not give ENV_FILE to compose"
casebmc-server list | tee /dev/stderr | grep -Eq '^demo +compose +active +up ' || fail "list"

# A stopped container makes it down at once (Docker events).
docker stop demo-app-1 >/dev/null
wait_for demo down 15
[ "$(count 'demo down')" = 2 ] || fail "on_down did not run for the stop"
docker start demo-app-1 >/dev/null
wait_for demo up 60

casebmc-server reload demo
[ "$(count 'demo reload')" = 1 ] || fail "reload"

# Only the monitor restarts (a package upgrade): handed over up, no on_down.
systemctl restart casebmc-server-monitor@demo.service
sleep 3
[ "$(state demo)" = up ] || fail "not up after the monitor's restart"
[ "$(count 'demo down')" = 2 ] || fail "on_down ran at the monitor's restart"
journalctl --no-pager -u casebmc-server-monitor@demo.service | grep -q "taken over from the previous monitor" ||
    fail "the new monitor did not take over"

# Installed again with a change: files in place (the container sees them),
# the stack keeps running.
rm -rf "$OUT/demo2"
cp -r "$T/demo" "$OUT/demo2"
echo changed >"$OUT/demo2/html/index.html"
casebmc-server install demo --dir "$OUT/demo2" | tee "$OUT/install" >&2
grep -q "changed html/index.html" "$OUT/install" || fail "install did not report the change"
[ "$(docker exec demo-app-1 cat /www/index.html)" = changed ] || fail "the container does not see the new file"
[ "$(state demo)" = up ] || fail "install disturbed the stack"

# A change of the monitor's settings alone: the monitor restarts at once
# (handing over, no on_down); the stack needs nothing.
sed -i 's/^down_after = 2$/down_after = 3/' "$OUT/demo2/stack.toml"
casebmc-server install demo --dir "$OUT/demo2" | tee "$OUT/install" >&2
grep -q "the monitor restarted with the new settings" "$OUT/install" || fail "install did not restart the monitor"
! grep -q "still running the old version" "$OUT/install" || fail "a monitor setting asked for a restart of the stack"
sleep 3
[ "$(state demo)" = up ] || fail "not up after the monitor's restart by install"
[ "$(count 'demo down')" = 2 ] || fail "on_down ran at the monitor's restart by install"

casebmc-server stop demo
wait_for demo stopped 30
[ -z "$(containers demo)" ] || fail "containers left after stop"
! systemctl is-enabled --quiet casebmc-server-stack@demo.service || fail "still enabled after stop"
casebmc-server start demo
wait_for demo up 120

echo "== local"
casebmc-server install loop --dir "$T/loop"
wait_for loop up 30
pid=$(systemctl show -P MainPID casebmc-server-stack@loop.service)
[ "$(ps -o user= -p "$pid")" = nobody ] || fail "exec does not run as its user"
grep -q '"values":{"n":42,"stack":"loop"}' /run/casebmc-server/loop.json || fail "info's values are not in the state"

echo "== schedule"
casebmc-server install job --dir "$T/job"
systemctl is-active --quiet casebmc-server-stack@job.timer || fail "the timer is not active"
wait_for job up 30
casebmc-server run job
[ -e /var/lib/casebmc-server/job/data/ran ] || fail "the run did not run"
grep -q '"ok":true' /var/lib/casebmc-server/job/last-run.json || fail "last-run.json"
touch /var/lib/casebmc-server/job/data/fail
! casebmc-server run job || fail "a failing run succeeded"
wait_for job down 15
rm /var/lib/casebmc-server/job/data/fail
casebmc-server run job
wait_for job up 15

echo "== unit"
printf '[Service]\nExecStart=/bin/sleep infinity\n[Install]\nWantedBy=multi-user.target\n' >/etc/systemd/system/ci-dummy.service
systemctl daemon-reload
casebmc-server install watched --dir "$T/watched"
systemctl is-active --quiet ci-dummy.service || fail "the unit was not started"
wait_for watched up 30
! casebmc-server stop watched 2>/dev/null || fail "a critical stack stopped without --force"
casebmc-server stop watched --force
wait_for watched stopped 30
! systemctl is-active --quiet ci-dummy.service || fail "the unit still runs"
casebmc-server start watched
wait_for watched up 30
casebmc-server remove watched --force
systemctl is-active --quiet ci-dummy.service || fail "remove stopped the unit it only watched"
[ ! -e /etc/systemd/system/casebmc-server-monitor@watched.service ] || fail "the monitor's unit is left"

echo "== taken over from casebmc-server 0.x"
docker compose --project-name old -f "$T/old/compose.yaml" up -d --wait >/dev/null
before=$(containers old)
printf '[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/true\nExecStopPost=/usr/sbin/casebmc-stack __stop %%i\n[Install]\nWantedBy=multi-user.target\n' \
    >/etc/systemd/system/casebmc-stack@.service
printf '[Service]\nExecStart=/bin/sleep infinity\nExecStopPost=/usr/sbin/casebmc-stack __monitor-stop %%i\n' \
    >/etc/systemd/system/casebmc-stack-monitor@.service
systemctl daemon-reload
systemctl enable --now casebmc-stack@old.service
systemctl start casebmc-stack-monitor@old.service
printf '{"state":"up","since":1,"checked":%s}' "$(date +%s)" >/run/casebmc-server/old.json
casebmc-server install old --dir "$T/old" | tee "$OUT/install" >&2
grep -q "taking over from casebmc-stack@old.service" "$OUT/install" || fail "no takeover"
! systemctl is-active --quiet casebmc-stack-monitor@old.service || fail "the old monitor still runs"
[ ! -e /etc/systemd/system/multi-user.target.wants/casebmc-stack@old.service ] || fail "the old stack is still enabled"
sleep 4
[ "$(state old)" = up ] || fail "not up after the takeover"
[ "$(count 'old down')" = 0 ] || fail "on_down ran at the takeover"
[ "$(containers old)" = "$before" ] || echo "note: Compose created the container again at the takeover" >&2

echo "== a start that fails"
! casebmc-server install broken --dir "$T/broken" || fail "a stack whose container ends started"
[ "$(state broken)" = down ] || fail "a failed start is not shown as down"
grep -q '"stale_after":0' /run/casebmc-server/broken.json || fail "a failed start's state goes stale"
casebmc-server remove broken
[ ! -e /run/casebmc-server/broken.json ] || fail "the state is left after remove"

echo "== check, remove"
casebmc-server check
casebmc-server check "$T/demo"
casebmc-server check "$(dirname "$0")/../stacks/_template-compose"
casebmc-server remove demo
[ -z "$(containers demo)" ] || fail "containers left after remove"
[ ! -e /etc/systemd/system/casebmc-server-stack@demo.service ] || fail "units left after remove"
[ ! -e /etc/casebmc-server/stacks/demo ] || fail "files left after remove"
[ -d /etc/casebmc-server/secrets/demo ] || fail "remove took the secrets without --purge"
casebmc-server doctor || true

echo "casebmc-server: all good"
