#!/usr/bin/env bash
# Replay the ARM64 window geometry without an X server or input device.
set -euo pipefail
source <(sed -n '/^scenario_off_bug_toggles_menu() {$/,/^}$/p' "$(dirname "$0")/run.sh")

ensure_companion() { :; }
ensure_off() { :; }
phase() { echo off; }
sleep() { :; }
die() { echo "$*" >&2; exit 1; }

height=600
clicks=0
window_height() { echo "$height"; }
window_origin() { echo 15956 "$((1024 - 48 - height))"; }
warp() { pointer_x=$1; pointer_y=$2; }
uinput_cmd() {
  [[ $1 == click ]] || die "unexpected input $1"
  local left top
  read -r left top < <(window_origin)
  (( pointer_x == left + 30 && pointer_y == top + 30 )) ||
    die "missed bug at window origin $left,$top"
  clicks=$((clicks + 1))
  if (( clicks == 1 )); then height=960; else height=600; fi
}

scenario_off_bug_toggles_menu
(( clicks == 2 && height == 600 )) || die "expected one open and one close"
