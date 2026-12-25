#!/bin/sh
# Measures how launchd starts a job for WatchPaths and StartInterval, with two temporary LaunchAgents.
# The agents are loaded from a temporary folder (not ~/Library/LaunchAgents), so they do not survive a logout,
# and both are unloaded when the script exits.
#
# Usage: experiments/launchd-triggers/run.sh [<results-file>]
set -eu

here=$(cd "$(dirname "$0")" && pwd)
results=${1:-"$here/results/$(date +%Y-%m-%d_%H-%M-%S).log"}
work=$(mktemp -d)
watched="$work/watched"
domain="gui/$(id -u)"
watch_label=local.meeting-minutes-runner.experiment.watch
interval_label=local.meeting-minutes-runner.experiment.interval
mkdir -p "$watched" "$(dirname "$results")"
: > "$work/launches.log"

now() { /usr/bin/perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
event() { echo "$(now) event $*" >> "$work/launches.log"; }
wait_s() { /bin/sleep "$1"; }
launches_since() { awk -v t="$1" '$2 == "start" && $1 >= t' "$work/launches.log" | wc -l | tr -d ' '; }

plist() {
  # plist <label> <name> <key-xml>
  cat > "$work/$1.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$1</string>
  <key>ProgramArguments</key>
  <array><string>/bin/sh</string><string>$here/job.sh</string><string>$work</string><string>$2</string></array>
  $3
  <key>StandardErrorPath</key><string>$work/$2.err</string>
</dict>
</plist>
EOF
}

cleanup() {
  launchctl bootout "$domain/$watch_label" 2>/dev/null || true
  launchctl bootout "$domain/$interval_label" 2>/dev/null || true
  {
    echo "# launchd trigger experiment, $(date '+%Y-%m-%d %H:%M:%S %Z'), macOS $(sw_vers -productVersion)"
    echo "# columns: unix time, kind, details"
    cat "$work/launches.log"
    echo "# environment variable names seen by the job (union):"
    cat "$work"/env.* 2>/dev/null | sort -u | tr '\n' ' '
    echo
    for f in "$work"/*.err; do [ -s "$f" ] && { echo "# stderr of $(basename "$f"):"; cat "$f"; }; done
  } > "$results"
  rm -rf "$work"
  echo "results: $results"
}
trap cleanup EXIT

# ---- WatchPaths on a folder ----
plist "$watch_label" watch "<key>WatchPaths</key><array><string>$watched</string></array>"
echo 15 > "$work/sleep"
t=$(now); event "bootstrap watch agent"
launchctl bootstrap "$domain" "$work/$watch_label.plist"
wait_s 5
event "check: launches after load = $(launches_since "$t")"

# 1. A file renamed into the folder, as a finished recording arrives.
touch "$work/a.mp4"; t=$(now); event "rename a.mp4 into watched"
mv "$work/a.mp4" "$watched/"
wait_s 4
event "check: launches after first rename = $(launches_since "$t")"

# 2. Another file arrives while the job runs (it sleeps 15 s).
touch "$work/b.mp4"; t=$(now); event "rename b.mp4 into watched while the job runs"
mv "$work/b.mp4" "$watched/"
wait_s 30
event "check: launches during and after the run = $(launches_since "$t")"

# 3. Only the content of a file in the folder changes.
echo 0 > "$work/sleep"
t=$(now); event "append to watched/a.mp4"
echo data >> "$watched/a.mp4"
wait_s 12
event "check: launches after appending to a file in the folder = $(launches_since "$t")"

# 4. Writes inside a subfolder, as a recording in progress is written every 2 s.
t=$(now); event "mkdir watched/in-progress"
mkdir "$watched/in-progress"
wait_s 12
event "check: launches after creating the subfolder = $(launches_since "$t")"
echo start > "$watched/in-progress/c.mp4"
wait_s 12
t=$(now); event "append to watched/in-progress/c.mp4 every 2 s for 20 s"
i=0
while [ $i -lt 10 ]; do echo data >> "$watched/in-progress/c.mp4"; wait_s 2; i=$((i + 1)); done
wait_s 4
event "check: launches while a file in the subfolder grew = $(launches_since "$t")"

# 5. Two arrivals 3 s apart with a job that exits at once: is the second start delayed?
wait_s 12
touch "$work/d.mp4" "$work/e.mp4"
t=$(now); event "rename d.mp4, then e.mp4 3 s later; the job exits at once"
mv "$work/d.mp4" "$watched/"
wait_s 3
mv "$work/e.mp4" "$watched/"
wait_s 20
event "check: launches for two quick arrivals = $(launches_since "$t")"

# 6. The job writes a report into the folder itself (temporary name, then rename), once.
wait_s 12
touch "$work/selfwrite" "$work/f.mp4"
t=$(now); event "rename f.mp4; the job writes out.html into the folder once"
mv "$work/f.mp4" "$watched/"
wait_s 40
event "check: launches after a job that wrote into the folder = $(launches_since "$t")"
rm -f "$work/selfwrite"
launchctl bootout "$domain/$watch_label"; event "bootout watch agent"

# ---- StartInterval with a job that runs longer than the interval ----
echo 25 > "$work/sleep"
plist "$interval_label" interval "<key>StartInterval</key><integer>10</integer>"
t=$(now); event "bootstrap interval agent: every 10 s, the job runs 25 s"
launchctl bootstrap "$domain" "$work/$interval_label.plist"
wait_s 75
event "check: interval launches in 75 s = $(launches_since "$t")"
launchctl bootout "$domain/$interval_label"; event "bootout interval agent"
