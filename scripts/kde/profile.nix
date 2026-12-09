# The KDE session's programs (scripts/kde/run.sh): aarch64-linux packages
# from nixpkgs' cache, joined into one tree as NixOS's system profile is
# (bin, lib/qt-6/plugins, share, etc/xdg). The join is the Mac's buildEnv:
# it only makes links, so nothing is built for Linux.
let
  flake = builtins.getFlake "nixpkgs";
  mac = flake.legacyPackages.aarch64-darwin;
  l = flake.legacyPackages.aarch64-linux;
  k = l.kdePackages;
in
mac.buildEnv {
  name = "macwl-kde-profile";
  paths = [
    # KWin, nested in macwl's compositor, and Plasma on it.
    k.kwin k.plasma-workspace k.plasma-desktop k.plasma-integration k.libplasma k.plasma5support
    k.kactivitymanagerd k.plasma-activities k.kglobalacceld k.kded k.kscreen k.libkscreen
    k.milou k.kmenuedit k.ksystemstats k.libksysguard k.plasma-systemmonitor k.systemsettings
    k.kde-cli-tools k.ocean-sound-theme
    # Frameworks and Qt modules Plasma loads as plugins or QML, not links.
    k.qtbase k.qtwayland k.qtdeclarative k.qtsvg k.qtimageformats k.qt5compat k.qtmultimedia
    k.qtvirtualkeyboard k.kirigami k.kdeclarative k.qqc2-desktop-style k.qqc2-breeze-style
    k.frameworkintegration k.kwayland k.kio k.kio-extras k.kservice k.kconfig k.kcoreaddons
    k.kpackage k.knotifications k.kitemmodels k.ksvg k.kguiaddons k.kiconthemes
    # Look and feel.
    k.breeze k.breeze-icons k.breeze-gtk l.hicolor-icon-theme l.dejavu_fonts l.noto-fonts
    l.xkeyboard_config
    # Apps.
    k.konsole k.dolphin
    # The session's plumbing, and Mesa (Venus and Zink, docs/gpu.md).
    l.dbus l.bashInteractive l.coreutils l.mesa l.libglvnd l.xwayland
  ];
  pathsToLink = [ "/bin" "/lib" "/share" "/etc" "/libexec" ];
  ignoreCollisions = true;
}
