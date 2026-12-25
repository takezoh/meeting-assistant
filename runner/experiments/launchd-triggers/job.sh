#!/bin/sh
# The job that the experiment's LaunchAgents start. It logs each start and end, dumps its environment, and,
# when asked, writes a file into the watched folder the way the runner will write a report.
work="$1"
name="$2"
now() { /usr/bin/perl -MTime::HiRes=time -e 'printf "%.3f", time'; }

seconds=$(cat "$work/sleep" 2>/dev/null || echo 0)
echo "$(now) start $name pid=$$ sleep=$seconds" >> "$work/launches.log"
env | cut -d= -f1 | sort > "$work/env.$name.$$"

if [ -f "$work/selfwrite" ] && [ ! -e "$work/watched/out.html" ]; then
  echo report > "$work/watched/.out.html.tmp"
  mv "$work/watched/.out.html.tmp" "$work/watched/out.html"
  echo "$(now) wrote out.html pid=$$" >> "$work/launches.log"
fi

sleep "$seconds"
echo "$(now) end $name pid=$$" >> "$work/launches.log"
