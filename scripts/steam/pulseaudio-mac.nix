# PulseAudio for the Mac side of a Steam session (scripts/steam/run.sh):
# the guest's sound (Steam's, and Wine's winepulse for a game) goes to a
# PulseAudio server on the Mac, which plays it through CoreAudio. nixpkgs'
# own, with pulseaudio-coreaudio-latency.patch: the CoreAudio sink's
# latency is the device's, not the server's default of 250 ms.
let
  pkgs = import (builtins.getFlake "nixpkgs") {};
in pkgs.pulseaudio.overrideAttrs (o: {
  patches = (o.patches or []) ++ [ ./pulseaudio-coreaudio-latency.patch ];
})
