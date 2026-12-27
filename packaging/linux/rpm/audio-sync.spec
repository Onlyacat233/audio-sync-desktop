Name:           audio-sync
Version:        %{pkg_version}
Release:        1%{?dist}
Summary:        Audio Sync for desktop (LAN Wi-Fi audio sync receiver and source)
License:        GPL-3.0-only
URL:            https://github.com/Onlyacat233/audio-sync-desktop

BuildArch:      x86_64
AutoReqProv:    yes

%description
Audio Sync for desktop is a LAN Wi-Fi audio sync desktop app (receiver and
source) compatible with Android 1.1.x (protocol v2), featuring low-latency
clock sync, jitter buffering, Opus/PCM/ADPCM codecs, and lossless local
monitor sync on Linux via PulseAudio / PipeWire.

%install
rm -rf %{buildroot}
install -Dm755 %{_sourcedir}/audio-sync %{buildroot}%{_bindir}/audio-sync
install -Dm644 %{_sourcedir}/io.github.onlyacat233.audiosync.desktop %{buildroot}%{_datadir}/applications/io.github.onlyacat233.audiosync.desktop
install -Dm644 %{_sourcedir}/io.github.onlyacat233.audiosync.png %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/io.github.onlyacat233.audiosync.png
install -Dm644 %{_sourcedir}/io.github.onlyacat233.audiosync.metainfo.xml %{buildroot}%{_datadir}/metainfo/io.github.onlyacat233.audiosync.metainfo.xml
install -Dm644 %{_sourcedir}/LICENSE %{buildroot}%{_licensedir}/%{name}/LICENSE
install -Dm644 %{_sourcedir}/LICENSE.zh-CN %{buildroot}%{_licensedir}/%{name}/LICENSE.zh-CN

%files
%license LICENSE LICENSE.zh-CN
%{_bindir}/audio-sync
%{_datadir}/applications/io.github.onlyacat233.audiosync.desktop
%{_datadir}/icons/hicolor/256x256/apps/io.github.onlyacat233.audiosync.png
%{_datadir}/metainfo/io.github.onlyacat233.audiosync.metainfo.xml
