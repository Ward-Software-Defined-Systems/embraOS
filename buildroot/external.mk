# Rust target triple of the embraOS binaries, which link against the image's
# glibc (scripts/lib/image-common.sh, export_image_toolchain), selected by
# the Buildroot architecture (set via embraos_x86_64_defconfig /
# embraos_aarch64_defconfig). Each package .mk uses $(EMBRAOS_RUST_TARGET)
# in its _SITE, so one committed tree builds both arches with no per-arch
# sed of the package makefiles.
EMBRAOS_RUST_TARGET = $(if $(BR2_aarch64),aarch64-unknown-linux-gnu,x86_64-unknown-linux-gnu)

include $(sort $(wildcard $(BR2_EXTERNAL_EMBRAOS_PATH)/package/*/*.mk))

# The build directory stays out of the packages that would compile it in
# (scripts/lib/build-paths.sh has the rest of this). sqlite's shell, WebKit
# and the model server (package/embra-llama-cpp) name their own sources
# through __FILE__, and NVIDIA's kernel modules (package/embra-nvidia) the
# kernel's headers; both recipes take the map from here. Poppler and openjpeg
# are handed it too, and name nothing as they are built. On a Linux host
# Buildroot's directory lies under the builder's home: the compiler is handed
# a stand-in for it. Buildroot hands a cmake package its flags through the
# toolchain file, which stands back when the command line names them, so
# WebKit's two lines carry the target's own flags in front. libpsl's table
# names the list it was made from: buildroot/patches/libpsl.
EMBRAOS_BUILD_DIR_MAP = -ffile-prefix-map=$(BASE_DIR)=/buildroot
SQLITE_CFLAGS += $(EMBRAOS_BUILD_DIR_MAP)
WPEWEBKIT_CONF_OPTS += \
	-DCMAKE_C_FLAGS="$(TARGET_CFLAGS) $(EMBRAOS_BUILD_DIR_MAP)" \
	-DCMAKE_CXX_FLAGS="$(TARGET_CXXFLAGS) $(EMBRAOS_BUILD_DIR_MAP)"

# The advisories of curl are published against the product `curl`. The recipe
# names libcurl, and Buildroot's check (support/scripts/cve-check) then finds
# none, whatever the version.
LIBCURL_CPE_ID_PRODUCT = curl

# Poppler, the brain's PDF reader, and openjpeg, which draws the JPEG 2000
# pictures of a scanned page: the library and three of Poppler's utilities
# are what the brain runs (crates/embra-brain/src/media/documents/). Poppler's
# recipe switches on what it finds in the tree, and this tree has GLib (for
# WPE) and curl (for git): neither reads a PDF, so both stay out of it, with
# the C++ binding nothing links. openjpeg's own programs are not built. Both
# are compiled with the stand-in for the build directory, as WebKit is, and
# each installs its licence text beside its files (LICENSE, section 4).
# assert_document_readers (scripts/lib/image-common.sh) reads all of it back.
# An option changed here after a build needs `make poppler-dirclean` (or
# openjpeg's): Buildroot rebuilds nothing whose options changed.
POPPLER_CONF_OPTS += \
	-DENABLE_GLIB=OFF \
	-DENABLE_CPP=OFF \
	-DENABLE_LIBCURL=OFF \
	-DCMAKE_C_FLAGS="$(TARGET_CFLAGS) $(EMBRAOS_BUILD_DIR_MAP)" \
	-DCMAKE_CXX_FLAGS="$(TARGET_CXXFLAGS) $(POPPLER_CXXFLAGS) $(EMBRAOS_BUILD_DIR_MAP)"
OPENJPEG_CONF_OPTS += \
	-DBUILD_CODEC=OFF \
	-DCMAKE_C_FLAGS="$(TARGET_CFLAGS) $(EMBRAOS_BUILD_DIR_MAP)"

define EMBRAOS_POPPLER_LICENSE
	$(INSTALL) -D -m 0644 $(@D)/COPYING $(TARGET_DIR)/usr/share/licenses/poppler/COPYING
endef
POPPLER_POST_INSTALL_TARGET_HOOKS += EMBRAOS_POPPLER_LICENSE

define EMBRAOS_OPENJPEG_LICENSE
	$(INSTALL) -D -m 0644 $(@D)/LICENSE $(TARGET_DIR)/usr/share/licenses/openjpeg/LICENSE
endef
OPENJPEG_POST_INSTALL_TARGET_HOOKS += EMBRAOS_OPENJPEG_LICENSE

# Mesa's drivers for a GPU, which Kconfig cannot give this image, the same on
# both architectures: radeonsi (AMD's) and svga (VMware's virtual GPU), which
# Kconfig holds to x86; iris (Intel's); and the Vulkan drivers ANV (intel)
# and RADV (amd). Kconfig's iris and ANV select the OpenCL compiler for the
# target (clang, libclc, SPIRV-LLVM-Translator and SPIRV-Tools, which nothing
# in the image runs), and Kconfig has no RADV. Here the OpenCL kernels iris and
# ANV carry are compiled at build time by the host's mesa_clc and vtn_bindgen2
# (host-mesa3d, built with iris as Buildroot builds it for Kconfig's iris), and
# the image gets the drivers alone. llvmpipe and virgl (virtio-gpu's) are
# Kconfig's, in both defconfigs.
#
# What Kconfig's radeonsi would select stands in both defconfigs (libdrm's
# amdgpu and radeon, LLVM's AMDGPU backend, elfutils), and elfutils is a
# dependency of Mesa here, where Kconfig's own symbol would have made it one.
# svga asks nothing of libdrm: libdrm's vmwgfx option, which Kconfig's svga
# selects, is another library's.
#
# meson takes the last of two -D for one option, so these follow the recipe's
# own -Dvulkan-drivers=. Mesa refuses a build whose RTTI is not that of the
# LLVM it is built with, and the LLVMs have RTTI only with
# BR2_PACKAGE_LLVM_RTTI, which Kconfig's OpenCL selects: the recipe passes
# -Dcpp_rtti to the target's build alone, so the host's build gets it here,
# from the same symbol. Each Vulkan driver has one manifest, radeon_icd.json
# and intel_icd.json: the name per architecture takes the cross file's CPU,
# which Buildroot leaves empty (radeon_icd..json), and an image carries one
# architecture.
#
# The third Vulkan driver is Venus (virtio): a virtual machine's virtio-gpu
# whose hypervisor offers Vulkan, run by the host's GPU. Its build takes the
# protocol's sources from a meson wrap, a git clone of
# gitlab.freedesktop.org/virgl/venus-protocol at the tag Mesa's wrap names
# (subprojects/venus-protocol.wrap), and Buildroot runs meson with
# --wrap-mode=nodownload: the tag's archive is a second download of Mesa's
# recipe, with its sha256 in buildroot/patches/mesa3d/mesa3d.hash, unpacked
# after Mesa itself into the directory the wrap names. Nothing is fetched at
# configure time. The version moves with Mesa's wrap.
#
# The host tools and elfutils are prerequisites of Mesa's configure step by a
# rule of its own: Buildroot turns a recipe's dependencies into prerequisites
# when it reads the recipe, before this file, so the append to
# MESA3D_DEPENDENCIES alone would show in printvars and order nothing (one host
# directory: this tree has no per-package directories). assert_mesa_runtime
# (scripts/lib/image-common.sh) reads the drivers back from the root
# filesystem, the same list for both architectures.
MESA3D_GALLIUM_DRIVERS-y += radeonsi iris svga
HOST_MESA3D_GALLIUM_DRIVERS-y += iris
MESA3D_CONF_OPTS += \
	-Dmesa-clc=system \
	-Dprecomp-compiler=system \
	-Dvulkan-drivers=intel,amd,virtio \
	-Dvulkan-manifest-per-architecture=false
HOST_MESA3D_CONF_OPTS += -Dcpp_rtti=$(if $(BR2_PACKAGE_LLVM_RTTI),true,false)
EMBRAOS_MESA3D_HOST_TOOLS = host-mesa3d host-python-ply host-python-glslang
MESA3D_DEPENDENCIES += $(EMBRAOS_MESA3D_HOST_TOOLS) elfutils
$(MESA3D_TARGET_CONFIGURE): | $(EMBRAOS_MESA3D_HOST_TOOLS) elfutils
EMBRAOS_VENUS_PROTOCOL_VERSION = 1.1.3
EMBRAOS_VENUS_PROTOCOL_SOURCE = venus-protocol-v$(EMBRAOS_VENUS_PROTOCOL_VERSION).tar.gz
MESA3D_EXTRA_DOWNLOADS += https://gitlab.freedesktop.org/virgl/venus-protocol/-/archive/v$(EMBRAOS_VENUS_PROTOCOL_VERSION)/$(EMBRAOS_VENUS_PROTOCOL_SOURCE)
define EMBRAOS_MESA3D_STAGE_VENUS_PROTOCOL
	mkdir -p $(@D)/subprojects/venus-protocol-$(EMBRAOS_VENUS_PROTOCOL_VERSION)
	$(ZCAT) $(MESA3D_DL_DIR)/$(EMBRAOS_VENUS_PROTOCOL_SOURCE) | \
		$(TAR) --strip-components=1 -C $(@D)/subprojects/venus-protocol-$(EMBRAOS_VENUS_PROTOCOL_VERSION) $(TAR_OPTIONS) -
endef
MESA3D_POST_EXTRACT_HOOKS += EMBRAOS_MESA3D_STAGE_VENUS_PROTOCOL

# The kernel's banner (the first line of its log, /proc/version) names who
# built it: the login that ran the build and the host's name, unless its
# build is told another (scripts/mkcompile_h in the kernel's tree). An image
# names neither. The name is KERNEL_BUILT_BY in scripts/lib/build-paths.sh,
# which reads the built kernel back.
LINUX_MAKE_ENV += KBUILD_BUILD_USER=embraos KBUILD_BUILD_HOST=embraos
