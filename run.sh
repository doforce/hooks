#!/bin/sh
# Deploy hooksd as a systemd service on this machine.
#
#   ./run.sh              build a release binary, install it, start and enable
#   ./run.sh start        start it
#   ./run.sh stop         stop it
#   ./run.sh restart      stop then start
#   ./run.sh status       show whether it runs and the last journal lines
#   ./run.sh logs         follow the journal
#   ./run.sh -r           uninstall: stop, disable, remove unit and binary
#
# Deploying again rebuilds the binary and restarts the service, so what runs is
# always what is in src/. Options:
#
#   -c, --config <path>   config to install (default: the installed one)
#   --addr <addr>         listener address, default 127.0.0.1:8931
#   -n, --no-start        deploy without starting now
#   --user <name>         run the service as this user instead of root
#
# Uninstalling keeps /etc/hooksd/jobs.yaml, /etc/hooksd/hooksd.env, the state
# directory and the logs. Deleting a config you hand-edited is not something a
# script should guess at.

set -eu

NAME=hooksd
UNIT=$NAME.service
UNIT_DIR=/etc/systemd/system
UNIT_PATH=$UNIT_DIR/$UNIT
BIN_PATH=/usr/local/bin/$NAME
CONF_DIR=/etc/hooksd
CONF_PATH=$CONF_DIR/jobs.yaml
ENV_PATH=$CONF_DIR/hooksd.env
# Written on deploy, required by uninstall, so we never delete another unit.
MARKER=$CONF_DIR/.installed-by-run.sh
SOURCE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

ACTION=deploy
REQUESTED_CONFIG=
REQUESTED_ADDR=
NO_START=0
RUN_USER=

say() { printf 'run.sh: %s\n' "$*"; }
die() { printf 'run.sh: %s\n' "$*" >&2; exit 1; }

# The leading comment block, minus the shebang, is the help text.
usage() { awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; }

need_root() {
	if [ "$(id -u)" -ne 0 ]; then
		die "run this as root: sudo $0 $*"
	fi
}

systemctl_() {
	if ! command -v systemctl >/dev/null 2>&1; then
		die "systemctl is not installed; this script only manages systemd"
	fi
	systemctl "$@"
}

while [ $# -gt 0 ]; do
	case $1 in
	-h | --help) usage; exit 0 ;;
	start | stop | restart | status | logs | deploy) ACTION=$1 ;;
	-r | --remove | uninstall) ACTION=uninstall ;;
	-c | --config)
		shift
		[ $# -gt 0 ] || die "--config needs a path"
		REQUESTED_CONFIG=$1
		;;
	--addr)
		shift
		[ $# -gt 0 ] || die "--addr needs an address"
		REQUESTED_ADDR=$1
		;;
	-n | --no-start) NO_START=1 ;;
	--user)
		shift
		[ $# -gt 0 ] || die "--user needs a name"
		RUN_USER=$1
		;;
	*) die "unknown argument: $1 (try --help)" ;;
	esac
	shift
done

is_active() { systemctl_ is-active --quiet "$UNIT"; }

show_journal() { journalctl -u "$UNIT" -n 25 --no-pager 2>/dev/null || true; }

# Starts the service and says whether it survived a second. Returns 1 instead of
# exiting so the caller can decide what a failure means.
start_service() {
	systemctl_ enable "$UNIT" >/dev/null 2>&1 || true
	systemctl_ start "$UNIT"
	sleep 1
	if is_active; then
		return 0
	fi
	show_journal
	return 1
}

do_stop() {
	need_root stop
	if [ -f "$UNIT_PATH" ]; then
		systemctl_ stop "$UNIT" 2>/dev/null || true
		say "stopped $UNIT"
	else
		say "$UNIT is not installed, nothing to stop"
	fi
}

do_start() {
	need_root start
	if [ ! -f "$UNIT_PATH" ]; then
		die "$UNIT is not installed; run $0 first"
	fi
	if start_service; then
		say "$UNIT is running and enabled at boot"
	else
		die "$UNIT started and exited; the journal above says why"
	fi
}

do_status() {
	if [ -f "$UNIT_PATH" ]; then
		say "unit:   $UNIT_PATH"
	else
		say "unit:   not installed"
	fi
	if is_active; then
		say "state:  active"
	else
		say "state:  inactive"
	fi
	if systemctl_ is-enabled --quiet "$UNIT" 2>/dev/null; then
		say "boot:   enabled"
	else
		say "boot:   not enabled"
	fi
	if [ -x "$BIN_PATH" ]; then
		say "binary: $BIN_PATH $("$BIN_PATH" --version 2>/dev/null || echo unreadable)"
	fi
	if [ -f "$CONF_PATH" ]; then
		say "config: $CONF_PATH"
	fi
	printf '\n'
	show_journal
}

do_uninstall() {
	need_root uninstall
	if [ ! -f "$MARKER" ]; then
		die "$UNIT was not installed by this script, refusing to remove it"
	fi
	if [ -f "$UNIT_PATH" ]; then
		systemctl_ stop "$UNIT" 2>/dev/null || true
		systemctl_ disable "$UNIT" 2>/dev/null || true
		rm -f "$UNIT_PATH"
		systemctl_ daemon-reload
		say "removed $UNIT and stopped it starting at boot"
	fi
	rm -f "$BIN_PATH" "$MARKER"
	say "removed $BIN_PATH"
	say "kept $CONF_PATH, $ENV_PATH, the state directory and the logs"
}

case $ACTION in
status) do_status; exit 0 ;;
logs) exec journalctl -u "$UNIT" -f -n 50 ;;
stop) do_stop; exit 0 ;;
restart) do_stop; do_start; exit 0 ;;
start) do_start; exit 0 ;;
uninstall) do_uninstall; exit 0 ;;
deploy) ;;
esac

# --- deploy ---------------------------------------------------------------

need_root deploy
cd "$SOURCE"
if [ ! -f Cargo.toml ]; then
	die "$SOURCE does not look like the hooksd source tree"
fi
if ! command -v cargo >/dev/null 2>&1; then
	export PATH="$PATH:/root/.cargo/bin"
fi
if ! command -v cargo >/dev/null 2>&1; then
	die "cargo is not on PATH; install Rust first"
fi

# 1. Build first. A build failure then leaves the running service untouched,
#    which is the only reason this order matters.
say "building the release binary in $SOURCE"
if ! cargo build --release; then
	die "build failed; $UNIT was left alone"
fi
BUILT=target/release/$NAME
if [ ! -x "$BUILT" ]; then
	die "the build reported success but $BUILT is missing"
fi
# No strip here: the release profile sets strip = true and trim-paths = "object",
# so the binary cargo produced is already stripped and free of build-machine
# paths. A second strip could only differ when cargo and the system binutils
# disagree.

# 2. Install by rename. Writing over a file that a process is executing fails
#    with "text file busy"; a rename swaps the directory entry, so the old
#    process keeps its own inode and the service never dies mid-deploy.
install -d "$(dirname "$BIN_PATH")"
install -m 0755 "$BUILT" "$BIN_PATH.new"
mv -f "$BIN_PATH.new" "$BIN_PATH"
say "installed $BIN_PATH ($("$BIN_PATH" --version))"

# The service reads HOOKS_SECRET from $ENV_PATH. Load the same file before
# checking the config, so --check validates the environment the service gets.
if [ -f "$ENV_PATH" ]; then
	set -a
	# shellcheck disable=SC1090
	. "$ENV_PATH"
	set +a
fi

# 3. Config. An existing file wins, so redeploying never reverts an edit.
#
#    A config passed with --config is checked in place first and only then
#    moved into position. Writing it first and validating second would leave a
#    bad config installed behind a daemon that is still running happily, and the
#    damage would only show up at the next restart.
install -d "$CONF_DIR"
SEEDED=0
if [ -n "$REQUESTED_CONFIG" ]; then
	if [ ! -f "$REQUESTED_CONFIG" ]; then
		die "no such config: $REQUESTED_CONFIG"
	fi
	say "checking $REQUESTED_CONFIG"
	if ! "$BIN_PATH" --config "$REQUESTED_CONFIG" --check; then
		die "the config check failed; nothing was installed and $UNIT was left as it is"
	fi
	install -m 0644 "$REQUESTED_CONFIG" "$CONF_PATH"
	say "installed the config from $REQUESTED_CONFIG"
elif [ -f "$CONF_PATH" ]; then
	say "keeping the existing $CONF_PATH"
	say "checking $CONF_PATH"
	if ! "$BIN_PATH" --config "$CONF_PATH" --check; then
		die "the config check failed; $UNIT was left as it is"
	fi
else
	if [ ! -f examples/jobs.yaml ]; then
		die "no config at $CONF_PATH and no examples/jobs.yaml to copy"
	fi
	install -m 0644 examples/jobs.yaml "$CONF_PATH"
	SEEDED=1
	say "seeded $CONF_PATH from examples/jobs.yaml"
fi

# 5. Unit file. Generated rather than copied, so the paths and address always
#    match what this script just installed.
ADDR=${REQUESTED_ADDR:-127.0.0.1:8931}
{
	printf '%s\n' \
		"# Written by hooksd run.sh; re-running it rewrites this file." \
		"[Unit]" \
		"Description=hooksd: run commands when a watched git branch moves" \
		"After=network-online.target" \
		"Wants=network-online.target" \
		"" \
		"[Service]" \
		"Type=simple" \
		"# --foreground echoes one CSV line per event to stderr, so events reach" \
		"# the journal. Without it only lifecycle messages are visible there." \
		"ExecStart=$BIN_PATH --config $CONF_PATH serve $ADDR --foreground" \
		"# Jobs read HOOKS_SECRET from here. Keep this file mode 0600." \
		"EnvironmentFile=-$ENV_PATH" \
		"StandardOutput=journal" \
		"StandardError=journal" \
		"Restart=on-failure" \
		"RestartSec=5"
	if [ -n "$RUN_USER" ]; then
		printf 'User=%s\n' "$RUN_USER"
	fi
	printf '%s\n' \
		"# Each run gets its own process group. TERM reaches the daemon alone so it" \
		"# can stop those groups itself; systemd KILLs whatever is left after this." \
		"KillMode=mixed" \
		"TimeoutStopSec=30" \
		"# No ProtectSystem=strict: it would make everything outside a fixed list" \
		"# read-only, and this unit cannot know the dirs the config names. Checkouts" \
		"# and builds would then fail in ways that look like your commands are bad." \
		"NoNewPrivileges=true" \
		"PrivateTmp=true" \
		"" \
		"[Install]" \
		"WantedBy=multi-user.target"
} >"$UNIT_PATH"
chmod 0644 "$UNIT_PATH"
say "wrote $UNIT_PATH"

systemctl_ daemon-reload
: >"$MARKER"

if [ "$SEEDED" -eq 1 ]; then
	printf '\n'
	say "$CONF_PATH is still the shipped template, so it points at paths that"
	say "do not exist. Edit it, then run: $0 start"
	exit 0
fi

if [ "$NO_START" -eq 1 ]; then
	systemctl_ enable "$UNIT" >/dev/null
	say "enabled $UNIT at boot, not started (--no-start)"
	exit 0
fi

do_stop
if start_service; then
	say "enabled $UNIT at boot and started it"
	say "log: journalctl -u $UNIT -f"
else
	# A unit that cannot start should not be waiting at the next boot.
	systemctl_ disable "$UNIT" >/dev/null 2>&1 || true
	die "$UNIT failed to start, so it was not enabled; the journal above says why"
fi
