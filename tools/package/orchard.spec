Name: orchard
Version: %{app_version}
Release: 1
Summary: Save photos from an iPhone or iPad and exchange files with it
License: MIT
URL: https://github.com/PraneethReddy-github/orchard
Requires: usbmuxd, util-linux, glib2
Recommends: ffmpeg-free, libheif-tools, xdg-desktop-portal, bubblewrap
Suggests: ifuse, passt, uxplay, avahi, pulseaudio-utils, wireplumber
%global debug_package %{nil}
%global __strip /bin/true

%description
Orchard imports photos and videos and proves that they arrived, makes backups
and looks into them, and exchanges the clipboard and files with the phone
through the Shortcuts app. Nothing on the phone is deleted.

%install
mkdir -p %{buildroot}
cp -a %{root_folder}/. %{buildroot}/

%files
/usr/bin/orchard
/usr/bin/orchardd
/usr/bin/orchard-desktop
/usr/share/applications/*
/usr/share/metainfo/*
/usr/share/icons/hicolor/*/apps/*
%doc /usr/share/doc/orchard
