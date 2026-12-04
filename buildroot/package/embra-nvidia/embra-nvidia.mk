################################################################################
#
# embra-nvidia
#
# NVIDIA's driver for its GPUs from Turing on: the open kernel modules, the
# firmware they load, and the userspace the OS uses. Buildroot's own
# nvidia-driver recipe names a release from before the open modules
# (2026.02: 390.151), so the driver is this recipe's.
#
# One file is the source of all three: NVIDIA's installer for Linux on the
# image's architecture (NVIDIA publishes one for x86_64 and one for aarch64
# at each release, under the names Buildroot gives the two), a makeself
# archive, a shell header followed by a tar compressed with zstd. The tar is
# read here from the line the header names (`skip=`), and only the members
# this recipe installs are unpacked (EMBRA_NVIDIA_MEMBERS: a member that is
# missing stops the build); the header is not run. The two installers carry
# the same members under the same names, but for one library that NVIDIA's
# EGL loads on aarch64 alone (EMBRA_NVIDIA_LIBS).
#
# The pin is the version below and each installer's sha256 in
# embra-nvidia.hash, which NVIDIA publishes beside the file
# (`<file>.sha256sum`); they move together. Buildroot stops the build at a file whose sha256
# is not the hash file's. scripts/lib/image-common.sh reads the version from
# the line below (assert_nvidia_runtime): keep the line's form. A change of
# this directory builds the package again (clean_package_with_changed_recipe),
# and a kernel built after the package builds it again too
# (clean_modules_built_before_the_kernel): a module is built for one kernel.
#
# What is installed, and why:
# - the modules nvidia, nvidia-modeset, nvidia-drm and nvidia-uvm, built from
#   kernel-open against this image's kernel by Buildroot's kernel-module
#   infrastructure, into lib/modules/<kernel>/extra/nvidia. embrad loads them
#   for an NVIDIA display controller (crates/embrad/src/gpu.rs);
# - the firmware nvidia declares (MODULE_FIRMWARE: the GSP's and the ucodes of
#   Turing and of Ampere and later), under /lib/firmware/nvidia/<version>;
# - CUDA's driver library (libcuda) with its PTX compiler, for the model
#   server's CUDA backend, and libnvidia-gpucomp, which CUDA and EGL load;
# - NVML (libnvidia-ml) and nvidia-smi, which the GPU meter reads;
# - EGL through libglvnd: libEGL_nvidia with its vendor file 10_nvidia.json,
#   eglcore, glsi, glvkspirv and GLESv2; GBM: libnvidia-allocator as
#   /usr/lib/gbm/nvidia-drm_gbm.so, the backend Mesa's libgbm loads for a card
#   of nvidia-drm; and EGL's GBM and Wayland platforms (egl-gbm, egl-wayland,
#   egl-wayland2, their files under /usr/share/egl/egl_external_platform.d),
#   for the display console's launcher and its web process;
# - NVIDIA's licence, under /usr/share/licenses/nvidia.
# Not installed: GLX and the X server's driver, 32-bit libraries, Vulkan's
# ICD, OpenCL, NVVM and the tile compiler, video decoding and encoding, and
# the installer with its helpers (nvidia-modprobe: embrad makes the device
# nodes).
#
################################################################################

EMBRA_NVIDIA_VERSION = 620.85.02
# The architecture as NVIDIA names its installers, which is Buildroot's own
# name for it.
EMBRA_NVIDIA_ARCH = $(call qstrip,$(BR2_ARCH))
EMBRA_NVIDIA_SITE = https://download.nvidia.com/XFree86/Linux-$(EMBRA_NVIDIA_ARCH)/$(EMBRA_NVIDIA_VERSION)
EMBRA_NVIDIA_SOURCE = NVIDIA-Linux-$(EMBRA_NVIDIA_ARCH)-$(EMBRA_NVIDIA_VERSION).run
EMBRA_NVIDIA_LICENSE = NVIDIA Driver License Agreement, MIT or GPL-2.0 (kernel modules)
EMBRA_NVIDIA_LICENSE_FILES = LICENSE
EMBRA_NVIDIA_REDISTRIBUTE = NO
EMBRA_NVIDIA_EXTRACT_DEPENDENCIES = host-zstd
EMBRA_NVIDIA_DEPENDENCIES = libdrm libglvnd mesa3d wayland

# What is unpacked of the tar: the modules' source, the firmware, and the
# files installed below.
EMBRA_NVIDIA_MEMBERS = \
	kernel-open firmware LICENSE nvidia-smi 10_nvidia.json \
	$(EMBRA_NVIDIA_PLATFORMS) \
	$(foreach l,$(EMBRA_NVIDIA_LIBS),$(firstword $(subst :, ,$(l))))

# The header's own line of where the tar starts; nothing of it is run.
define EMBRA_NVIDIA_EXTRACT_CMDS
	set -o pipefail; \
	run=$(EMBRA_NVIDIA_DL_DIR)/$(EMBRA_NVIDIA_SOURCE); \
	skip=$$(sed -n '1,40{s/^skip=\([0-9][0-9]*\)$$/\1/p}' $$run | head -n1); \
	test -n "$$skip" || { echo "$$run: no skip= line in its header" >&2; exit 1; }; \
	tail -n +$$skip $$run | $(HOST_DIR)/bin/zstd -d -c | \
		$(TAR) -x -f - -C $(@D) --no-same-owner --no-same-permissions \
			$(EMBRA_NVIDIA_MEMBERS)
	chmod -R u+w $(@D)
endef

EMBRA_NVIDIA_MODULES = nvidia nvidia-modeset nvidia-drm nvidia-uvm

# kernel-open's Kbuild names the kernel's trees and the modules through
# variables of its own; NV_SPECTRE_V2 is what its wrapper Makefile passes
# by default. A module built outside the kernel's tree reaches the kernel's
# headers by their absolute paths, which __FILE__ would carry into the
# module: the compiler is handed the stand-in for Buildroot's directory
# (EMBRAOS_BUILD_DIR_MAP, external.mk) after the kernel's own flags.
EMBRA_NVIDIA_MODULE_MAKE_OPTS = \
	KCFLAGS="$(LINUX_CFLAGS) $(EMBRAOS_BUILD_DIR_MAP)" \
	IGNORE_CC_MISMATCH=1 \
	NV_KERNEL_SOURCES="$(LINUX_DIR)" \
	NV_KERNEL_OUTPUT="$(LINUX_DIR)" \
	NV_KERNEL_MODULES="$(EMBRA_NVIDIA_MODULES)" \
	NV_SPECTRE_V2=0 \
	INSTALL_MOD_DIR=extra/nvidia
EMBRA_NVIDIA_MODULE_SUBDIRS = kernel-open

# Each library under its own name, and the link its soname asks for. On
# aarch64 eglcore and glsi load one library more, libnvidia-rmapi-tegra,
# which the x86_64 driver does not have: without it NVIDIA's EGL does not
# load there.
EMBRA_NVIDIA_LIBS_AARCH64 = libnvidia-rmapi-tegra.so.$(EMBRA_NVIDIA_VERSION):
EMBRA_NVIDIA_LIBS = \
	$(if $(BR2_aarch64),$(EMBRA_NVIDIA_LIBS_AARCH64)) \
	libcuda.so.$(EMBRA_NVIDIA_VERSION):libcuda.so.1 \
	libnvidia-ptxjitcompiler.so.$(EMBRA_NVIDIA_VERSION):libnvidia-ptxjitcompiler.so.1 \
	libnvidia-gpucomp.so.$(EMBRA_NVIDIA_VERSION): \
	libnvidia-ml.so.$(EMBRA_NVIDIA_VERSION):libnvidia-ml.so.1 \
	libEGL_nvidia.so.$(EMBRA_NVIDIA_VERSION):libEGL_nvidia.so.0 \
	libnvidia-eglcore.so.$(EMBRA_NVIDIA_VERSION): \
	libnvidia-glsi.so.$(EMBRA_NVIDIA_VERSION): \
	libnvidia-glvkspirv.so.$(EMBRA_NVIDIA_VERSION): \
	libGLESv2_nvidia.so.$(EMBRA_NVIDIA_VERSION):libGLESv2_nvidia.so.2 \
	libnvidia-allocator.so.$(EMBRA_NVIDIA_VERSION):libnvidia-allocator.so.1 \
	libnvidia-egl-gbm.so.1.1.3:libnvidia-egl-gbm.so.1 \
	libnvidia-egl-wayland.so.1.1.20:libnvidia-egl-wayland.so.1 \
	libnvidia-egl-wayland2.so.1.0.2:libnvidia-egl-wayland2.so.1

EMBRA_NVIDIA_FIRMWARE = gsp_ga10x.bin gsp_tu10x.bin ucodes_ga10x.bin ucodes_tu10x.bin

EMBRA_NVIDIA_PLATFORMS = 15_nvidia_gbm.json 10_nvidia_wayland.json 09_nvidia_wayland2.json

define EMBRA_NVIDIA_INSTALL_TARGET_CMDS
	$(foreach l,$(EMBRA_NVIDIA_LIBS),\
		$(INSTALL) -D -m 0755 $(@D)/$(firstword $(subst :, ,$(l))) \
			$(TARGET_DIR)/usr/lib/$(firstword $(subst :, ,$(l)))$(sep)\
		$(if $(word 2,$(subst :, ,$(l))),\
			ln -sf $(firstword $(subst :, ,$(l))) \
				$(TARGET_DIR)/usr/lib/$(word 2,$(subst :, ,$(l)))$(sep)))
	mkdir -p $(TARGET_DIR)/usr/lib/gbm
	ln -sf ../libnvidia-allocator.so.1 $(TARGET_DIR)/usr/lib/gbm/nvidia-drm_gbm.so
	$(INSTALL) -D -m 0644 $(@D)/10_nvidia.json \
		$(TARGET_DIR)/usr/share/glvnd/egl_vendor.d/10_nvidia.json
	$(foreach j,$(EMBRA_NVIDIA_PLATFORMS),\
		$(INSTALL) -D -m 0644 $(@D)/$(j) \
			$(TARGET_DIR)/usr/share/egl/egl_external_platform.d/$(j)$(sep))
	$(INSTALL) -D -m 0755 $(@D)/nvidia-smi $(TARGET_DIR)/usr/bin/nvidia-smi
	$(foreach f,$(EMBRA_NVIDIA_FIRMWARE),\
		$(INSTALL) -D -m 0644 $(@D)/firmware/$(f) \
			$(TARGET_DIR)/lib/firmware/nvidia/$(EMBRA_NVIDIA_VERSION)/$(f)$(sep))
	$(INSTALL) -D -m 0644 $(@D)/LICENSE $(TARGET_DIR)/usr/share/licenses/nvidia/LICENSE
endef

$(eval $(kernel-module))
$(eval $(generic-package))
