# Packages whose version this tree sets over Buildroot's own: the file both
# defconfigs name as BR2_PACKAGE_OVERRIDE_FILE. Buildroot reads it before the
# package recipes (its Makefile, PACKAGE_OVERRIDE_FILE), so an `override`
# here beats the recipe's own assignment. A version set here needs the
# tarball's hashes in buildroot/patches/<package>/<package>.hash, which
# Buildroot reads beside the recipe's own hash file, and every patch of the
# package, Buildroot's and this tree's, has to apply to it. Guard
# each_version_override_mk_sets_has_its_tarballs_hashes (embra-boot).
#
# Mesa 26.3.1 over Buildroot 2026.02's 26.0.1: the fixes from 26.0.4 on that
# the GPU work needs (RADV on the Radeon 8060S among them), and Mesa's own
# EGL change of 26.0.8, 26.1.1 and 26.2.0, which offers a software GBM device
# (no render node) no EGL_WL_bind_wayland_display. Guard
# the_tree_carries_mesa_at_the_version_its_override_names (embra-boot).
override MESA3D_VERSION = 26.3.1
#
# What Mesa 26.3 asks of two of its dependencies (its meson.build), over
# Buildroot's 2.4.131 and 1.45: libdrm 2.4.133 for radeonsi and RADV, and
# wayland-protocols 1.49 for its Wayland platform, which both images build.
override LIBDRM_VERSION = 2.4.134
override WAYLAND_PROTOCOLS_VERSION = 1.50
#
# What git, curl, ssh and the Wi-Fi supplicant hand to other machines or take
# from them goes through the packages below; cryptsetup has its hashes from
# OpenSSL as well. Buildroot 2026.02.3 is the last release of its series, so
# their authors' later fixes are set here. A line goes when the pin moves to a
# release with that version or a newer one: an `override` would hold the older.
#
# OpenSSL over 3.6.2: the 3.6 series ended on 2026-11-01, and 3.5 is the
# long-term one, supported to April 2030. Buildroot went back to it for
# 2026.11 as well. buildroot/patches/libopenssl has the one upstream fix 3.5
# needs beside Buildroot's own patches.
override LIBOPENSSL_VERSION = 3.5.10
#
# OpenSSH over 10.2p1, whose ssh uses freed memory when a server changes its
# host key during a new key exchange (CVE-2026-60002, fixed in 10.4). The
# recipe has the version in two parts. OpenSSH published 10.7 under the name
# 10.7p2: the tarball called 10.7p1 is the same.
override OPENSSH_VERSION_MAJOR = 10.7
override OPENSSH_VERSION_MINOR = p2
#
# curl over 8.20.0: git's transport over https. It takes a server's name from
# the certificate's alternative names alone, and from its common name no more.
# Its configure knows some options of the recipe no longer (NTLM, SMB, NSS:
# gone from curl, and off in this image before), and says so in a warning.
override LIBCURL_VERSION = 8.24.0
#
# expat over 2.8.1: git parses with it what a server says that takes a push
# over WebDAV; fontconfig, D-Bus and Mesa read their own files with it.
override EXPAT_VERSION = 2.11.0
