#!/bin/sh
# Runs a private PipeWire, with its PulseAudio interface at $1/pulse/native, until killed.
export XDG_RUNTIME_DIR="$1" PIPEWIRE_RUNTIME_DIR="$1" PULSE_RUNTIME_PATH="$1/pulse"
export XDG_CONFIG_HOME="$1/config" XDG_STATE_HOME="$1/state"
mkdir -p "$1/pulse" "$1/state" "$1/config/wireplumber/bluetooth.lua.d"
# Containers and build machines have no login manager, and WirePlumber 0.4 quits without one.
cat > "$1/config/wireplumber/bluetooth.lua.d/51-no-logind.lua" <<LUA
bluez_monitor.properties["with-logind"] = false
bluez_midi_monitor.properties["with-logind"] = false
LUA
exec dbus-run-session -- sh -c 'pipewire & sleep 0.5; wireplumber & sleep 1; exec pipewire-pulse'
