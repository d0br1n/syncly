#!/bin/sh
# Runs a private PipeWire, with its PulseAudio interface at $1/pulse/native, until killed.
export XDG_RUNTIME_DIR="$1" PIPEWIRE_RUNTIME_DIR="$1" PULSE_RUNTIME_PATH="$1/pulse"
export XDG_CONFIG_HOME="$1/config" XDG_STATE_HOME="$1/state"
# Or the desktop's file helper mounts something there, and the folder cannot be removed afterwards.
export GIO_USE_VFS=local GVFS_DISABLE_FUSE=1
config="$1/config/wireplumber"
mkdir -p "$1/pulse" "$1/state" "$config/main.lua.d" "$config/bluetooth.lua.d"
# Keep away from the real sound card and Bluetooth, which belong to whoever uses this computer.
# WirePlumber 0.4 also quits when Bluetooth is on and there is no login manager.
echo 'alsa_monitor.enabled = false' > "$config/main.lua.d/51-no-hardware.lua"
cat > "$config/bluetooth.lua.d/51-no-hardware.lua" <<LUA
bluez_monitor.enabled = false
bluez_midi_monitor.enabled = false
LUA
exec dbus-run-session -- sh -c 'pipewire & sleep 0.5; wireplumber & sleep 1; exec pipewire-pulse'
