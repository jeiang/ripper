#!/usr/bin/env bash
# Times builds of rip side by side, as medians in µs: blood/bench.sh BIN...
# Each run has a throwaway home, on a tmpfs or in the empty directory $BENCH_HOME, and as many mounts and as long an
# environment as a desktop session. rip reads both.
set -euo pipefail

if [ "$1" != --inside ]; then
	box=()
	for i in {1..60}; do box+=(--tmpfs "/m/$i"); done
	for i in {1..130}; do box+=(--setenv "PAD$i" xxxxxxxxxxxxxxxxxxxxxxxx); done
	if [ -n "${BENCH_HOME:-}" ]; then box+=(--bind "$BENCH_HOME" /home); else box+=(--tmpfs /home); fi
	bins=()
	for b; do
		bins+=("/bins/${#bins[@]}")
		box+=(--ro-bind "$(realpath "$b")" "${bins[-1]}")
	done
	exec bwrap --unshare-user --unshare-pid --die-with-parent --new-session --proc /proc --dev /dev --tmpfs /tmp \
		--ro-bind /nix /nix --ro-bind /etc /etc --ro-bind-try /run/current-system /run/current-system \
		--ro-bind "$(realpath "$0")" /bench.sh --tmpfs /mnt/other --clearenv --setenv PATH "$PATH" --setenv HOME /home/u \
		"${box[@]}" --dir /home/u/w --chdir /home/u/w bash /bench.sh --inside "${bins[@]}"
fi
shift
bins=("$@")
T=/home/u/.local/share/Trash

# NAME RUNS PREPARE ARGS...: a row of the table. PREPARE runs before each run.
row() {
	local name=$1 runs=$2 prepare=$3 cmds=() b
	shift 3
	for b in "${bins[@]}"; do cmds+=("$b $*"); done
	echo "rm -rf $T /home/u/w/* /mnt/other/f; mkdir -p $T/files $T/info; $prepare" >/tmp/prepare
	hyperfine -N --style none --warmup 3 --runs "$runs" --prepare 'bash /tmp/prepare' --export-csv /tmp/csv "${cmds[@]}"
	awk -F, -v name="$name" 'BEGIN { printf "%-24s", name } NR > 1 { printf "%10d", $4 * 1e6 } END { print "" }' /tmp/csv
}

# N: puts a trash with N files in /home/u/seed.
seed() {
	rm -rf /home/u/seed
	mkdir -p /home/u/seed/files /home/u/seed/info
	for ((i = 1; i <= $1; i++)); do
		echo x >"/home/u/seed/files/f$i"
		printf '[Trash Info]\nPath=/home/u/w/f%d\nDeletionDate=2026-%02d-%02dT10:30:05\n' \
			$i $((1 + i % 12)) $((1 + i % 28)) >"/home/u/seed/info/f$i.trashinfo"
	done
}

names=$(seq -f f%g 1000 | tr '\n' ' ')
row 'version' 500 '' --version
row 'list, empty trash' 500 '' list
row 'put 1 file' 300 'touch f' f
row 'put 1000 files' 30 "touch $names" "$names"
mkdir -m 0 "/mnt/other/.Trash-$(id -u)"
row 'put 1 file, by copy' 100 'touch /mnt/other/f' /mnt/other/f
seed 1000
row 'restore 1000 files' 30 "cp -r /home/u/seed/. $T" restore "$names"
seed 10000
row 'list 10000 items' 30 "cp -r /home/u/seed/. $T" list --all
row 'empty 10000 items' 10 "cp -r /home/u/seed/. $T" empty --yes
