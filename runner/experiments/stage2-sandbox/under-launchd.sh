#!/bin/sh
# Runs the stage 2 probe (probe.rs), and a check that the venv's torch sees the GPU, from a temporary LaunchAgent
# with the runner's environment, so that claude's login and the GPU are checked as the runner's agent will meet them.
# The probe is built first. The agent is loaded from a temporary folder and unloaded when the script exits.
#
# Usage: experiments/stage2-sandbox/under-launchd.sh <claude> <venv-python> <skill-dir> <job-dir> <results-file>
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
claude=$1 python=$2 skill=$3 job=$4 results=$5
cargo build --quiet --manifest-path "$repo/Cargo.toml" --example stage2-probe
probe="$repo/target/debug/examples/stage2-probe"
label=local.meeting-minutes-runner.experiment.stage2
domain="gui/$(id -u)"
work=$(mktemp -d)
mkdir -p "$job" "$(dirname "$results")"
cat > "$work/job.sh" <<SCRIPT
#!/bin/sh
"$python" -c "import torch; print('mps available:', torch.backends.mps.is_available())" > "$work/gpu.txt" 2>&1
"$probe" "$claude" "$python" "$skill" "$job" "$results" > "$work/probe.out" 2>&1
touch "$work/done"
SCRIPT
cat > "$work/$label.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>/bin/sh</string><string>$work/job.sh</string></array>
  <key>RunAtLoad</key><true/>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
</dict></plist>
PLIST
cleanup() { launchctl bootout "$domain/$label" 2>/dev/null || true; cat "$work/gpu.txt" 2>/dev/null; tail -3 "$work/probe.out" 2>/dev/null; rm -rf "$work"; }
trap cleanup EXIT
launchctl bootstrap "$domain" "$work/$label.plist"
i=0
while [ ! -e "$work/done" ] && [ $i -lt 300 ]; do /bin/sleep 2; i=$((i + 1)); done
[ -e "$work/done" ] || echo "timed out"
