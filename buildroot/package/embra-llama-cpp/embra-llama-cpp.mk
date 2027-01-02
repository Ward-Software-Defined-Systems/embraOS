################################################################################
#
# embra-llama-cpp
#
# The model server of native models (experimental): llama.cpp's llama-server.
# Buildroot's own llama-cpp recipe names an older build (2026.02.3: b7271)
# and has no switch for the CPU backends as libraries, so the server is this
# recipe's and Buildroot's package is not selected (Config.in says so).
#
# The pin is three lines that move together: the version and the commit
# below, and the archive's sha256 in embra-llama-cpp.hash. The version is the
# number of a build of llama.cpp's main branch, the commit is the one that
# build was made from, and the archive is GitHub's tarball of the build's tag
# (b13494: the SOURCE line writes the letter). It is the build Ollama 0.40.25
# carries: it reads Muse Glimmer 1.5's image file, which the release before
# it (v1.2.0) does not. A release's tag is v<number>, and the SOURCE line's
# letter moves with it. The version starts with a digit either way: the
# build directory's name does then, which is how
# clean_package_with_changed_recipe knows the package's directories.
#
# Buildroot stops the build at an archive whose sha256 is not the hash
# file's, and this recipe at one that was not made from the commit
# (EMBRA_LLAMA_CPP_IDENTITY). The server says which build it is in every
# answer (system_fingerprint) and in /props: left to itself the build asks
# git for the number and the commit, and the git it finds from Buildroot's
# build directory is Buildroot's own, so both are handed to it.
#
# One patch of this tree's is applied to the archive
# (buildroot/patches/embra-llama-cpp): behind its start flag --steer the
# server takes a control vector with a request and returns a prompt's mean
# layer outputs. It is there for embraOS-QNM, and nothing passes the flag
# yet. It changes six files of the server, two of the argument parser and
# one model's graph: when the pin moves, the patch is read again against the
# new source, applied with no fuzz, and held against the server's own
# --control-vector as its description tells. The build stops at an image
# whose argument parser does not know the flag (assert_native_model_runtime).
#
# scripts/lib/image-common.sh reads the version from the line below
# (llama_cpp_version) for the checks of the root filesystem
# (assert_native_model_runtime): keep the line's form. A change of this
# directory builds the package again from its tarball
# (clean_package_with_changed_recipe): Buildroot rebuilds nothing whose
# options changed.
#
# What is built, and why:
# - the server alone (the target llama-server): no command-line tool, no web
#   page (LLAMA_BUILD_UI and LLAMA_USE_PREBUILT_UI, which would fetch one),
#   no TLS (LLAMA_OPENSSL), no child processes (LLAMA_SUBPROCESS) and no
#   download code. It listens on a UNIX socket and reads one file embraOS
#   checked;
# - the CPU backends as libraries the server loads at start (GGML_BACKEND_DL,
#   GGML_CPU_ALL_VARIANTS): one for each instruction set, down to a baseline
#   that needs none beyond the architecture's, since some machines embraOS
#   runs on have no AVX. GGML_NATIVE off: the build host's processor decides
#   nothing;
# - threads of its own, no OpenMP runtime; no BLAS;
# - what reads an image's file (Wuffs, in the multi-modal library) without
#   its routines for one instruction set (WUFFS_CONFIG__AVOID_CPU_ARCH): it
#   carries AVX2 ones for a JPEG and would choose them where it runs, and
#   below the AVX backends no file of the server holds an AVX instruction
#   (assert_native_model_runtime reads each back, and stops the build at
#   one that does);
# - the Vulkan backend beside the CPU ones, for AMD's and Intel's GPUs
#   through Mesa's RADV and ANV, in both images. It compiles its compute
#   shaders on the machine it runs on, when it first uses each, with a
#   shader compiler built into the backend (Shaderc, with glslang and
#   SPIRV-Tools): llama.cpp's build would fetch that compiler's sources,
#   and is handed package/embra-shaderc's instead, which are the four its
#   own list names (EMBRA_LLAMA_CPP_SHADERC_PINS stops the build when they
#   are not). The program that writes the list of the shaders' variants
#   runs on the build host: it is built by the host's own compilers, named
#   in a toolchain file of this recipe's rather than guessed by ggml.
#
# The compiler is handed the stand-in for Buildroot's directory
# (EMBRAOS_BUILD_DIR_MAP, external.mk): every file of llama.cpp names its
# source through __FILE__ in an assertion. Buildroot hands a cmake package
# its flags through the toolchain file, which stands back when the command
# line names them, so the two lines carry the target's own flags in front.
# No run path is written: a build tree's would name that directory, and
# /usr/lib is where the libraries are.
#
################################################################################

EMBRA_LLAMA_CPP_VERSION = 13494
EMBRA_LLAMA_CPP_COMMIT = 22089e2be17c78565b3a63f3d3a2285ff008f83e
EMBRA_LLAMA_CPP_SITE = https://github.com/ggml-org/llama.cpp/archive/refs/tags
EMBRA_LLAMA_CPP_SOURCE = b$(EMBRA_LLAMA_CPP_VERSION).tar.gz
EMBRA_LLAMA_CPP_LICENSE = MIT, BSD-2-Clause (xxhash), MIT or Apache-2.0 (Wuffs), Apache-2.0 (Shaderc, SPIRV-Tools), BSD-3-Clause, BSD-2-Clause, MIT, Apache-2.0 (glslang), MIT (SPIRV-Headers)
EMBRA_LLAMA_CPP_LICENSE_FILES = \
	LICENSE \
	vendor/cpp-httplib/LICENSE \
	licenses/LICENSE-jsonhpp \
	vendor/hash/xxhash/LICENSE \
	vendor/hash/rotate-bits/LICENSE.md \
	vendor/wuffs/LICENSE \
	licenses/LICENSE-shaderc
EMBRA_LLAMA_CPP_CPE_ID_VENDOR = ggml
EMBRA_LLAMA_CPP_CPE_ID_PRODUCT = llama.cpp
EMBRA_LLAMA_CPP_SUPPORTS_IN_SOURCE_BUILD = NO

EMBRA_LLAMA_CPP_CONF_OPTS = \
	-DCMAKE_C_FLAGS="$(TARGET_CFLAGS) $(EMBRAOS_BUILD_DIR_MAP) -DWUFFS_CONFIG__AVOID_CPU_ARCH" \
	-DCMAKE_CXX_FLAGS="$(TARGET_CXXFLAGS) $(EMBRAOS_BUILD_DIR_MAP)" \
	-DCMAKE_SKIP_RPATH=ON \
	-DLLAMA_BUILD_NUMBER=$(EMBRA_LLAMA_CPP_VERSION) \
	-DLLAMA_BUILD_COMMIT=$(EMBRA_LLAMA_CPP_COMMIT) \
	-DGGML_BACKEND_DL=ON \
	-DGGML_CPU_ALL_VARIANTS=ON \
	-DGGML_NATIVE=OFF \
	-DGGML_BACKEND_DIR=/usr/lib/llama-cpp \
	-DGGML_OPENMP=OFF \
	-DGGML_CCACHE=OFF \
	-DGGML_VULKAN=ON \
	-DGGML_BLAS=OFF \
	-DFETCHCONTENT_FULLY_DISCONNECTED=ON \
	-DLLAMA_BUILD_SERVER=ON \
	-DLLAMA_BUILD_TOOLS=ON \
	-DLLAMA_BUILD_TESTS=OFF \
	-DLLAMA_BUILD_EXAMPLES=OFF \
	-DLLAMA_BUILD_APP=OFF \
	-DLLAMA_BUILD_UI=OFF \
	-DLLAMA_USE_PREBUILT_UI=OFF \
	-DLLAMA_OPENSSL=OFF \
	-DLLAMA_SUBPROCESS=OFF \
	-DLLAMA_CONNECT=OFF \
	-DLLAMA_BUILD_IS_DEV=OFF

# The server's target and what it links, nothing else of the tree (the
# server lives under tools/, so LLAMA_BUILD_TOOLS is on above).
EMBRA_LLAMA_CPP_BUILD_OPTS = --target llama-server

# host-python3: the shader compiler's sources write tables of their own with
# it when they are built.
EMBRA_LLAMA_CPP_DEPENDENCIES += vulkan-headers vulkan-loader host-embra-shaderc host-python3
EMBRA_LLAMA_CPP_CONF_OPTS += \
	-DGGML_VULKAN_SHADERC_SOURCE_DIR=$(HOST_EMBRA_SHADERC_DIR) \
	-DGGML_VULKAN_SHADERS_GEN_TOOLCHAIN=$(@D)/host-toolchain.cmake
define EMBRA_LLAMA_CPP_HOST_TOOLCHAIN
	printf '%s\n' \
		'set(CMAKE_C_COMPILER "$(HOSTCC_NOCCACHE)")' \
		'set(CMAKE_CXX_COMPILER "$(HOSTCXX_NOCCACHE)")' \
		'set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)' \
		'set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY NEVER)' \
		'set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE NEVER)' \
		> $(@D)/host-toolchain.cmake
endef
EMBRA_LLAMA_CPP_PRE_CONFIGURE_HOOKS += EMBRA_LLAMA_CPP_HOST_TOOLCHAIN

# The archive is the tag's, and GitHub writes the commit a tag's archive was
# made from into the archive's first block: the commit above is that one, or
# the server would name a build it is not.
define EMBRA_LLAMA_CPP_IDENTITY
	gzip -dc $(EMBRA_LLAMA_CPP_DL_DIR)/$(EMBRA_LLAMA_CPP_SOURCE) | head -c 1024 | grep -a -q 'comment=$(EMBRA_LLAMA_CPP_COMMIT)' || { \
		echo "embra-llama-cpp: the archive $(EMBRA_LLAMA_CPP_SOURCE) was not made from the commit the recipe names ($(EMBRA_LLAMA_CPP_COMMIT)): the version, the commit and the hash move together" >&2; \
		exit 1; }
endef
EMBRA_LLAMA_CPP_PRE_CONFIGURE_HOOKS += EMBRA_LLAMA_CPP_IDENTITY

# The shader compiler is built from the four sources llama.cpp itself names
# for it, or not at all: its list (sources.json) names each by its commit,
# and package/embra-shaderc's pins are those commits. shaderc's own archive
# is its tag's, and GitHub writes the commit a tag's archive was made from
# into the archive's first block.
EMBRA_LLAMA_CPP_SHADERC_LIST = $(@D)/ggml/src/ggml-vulkan/cmake/shaderc/sources.json
define EMBRA_LLAMA_CPP_SHADERC_PINS
	for pin in $(EMBRA_SHADERC_COMMIT) $(EMBRA_SHADERC_GLSLANG) $(EMBRA_SHADERC_SPIRV_TOOLS) $(EMBRA_SHADERC_SPIRV_HEADERS); do \
		grep -q "/tar.gz/$$pin\"" $(EMBRA_LLAMA_CPP_SHADERC_LIST) || { \
			echo "embra-llama-cpp: package/embra-shaderc pins $$pin, which llama.cpp $(EMBRA_LLAMA_CPP_VERSION) does not name among its shader compiler's sources ($(EMBRA_LLAMA_CPP_SHADERC_LIST)): move embra-shaderc's pins to that list's" >&2; \
			exit 1; }; \
	done
	test "$$(grep -c '"url"' $(EMBRA_LLAMA_CPP_SHADERC_LIST))" = 4 || { \
		echo "embra-llama-cpp: llama.cpp $(EMBRA_LLAMA_CPP_VERSION) names other than four sources for its shader compiler ($(EMBRA_LLAMA_CPP_SHADERC_LIST)): package/embra-shaderc carries four" >&2; \
		exit 1; }
	gzip -dc $(HOST_EMBRA_SHADERC_DL_DIR)/$(HOST_EMBRA_SHADERC_SOURCE) | head -c 1024 | grep -a -q 'comment=$(EMBRA_SHADERC_COMMIT)' || { \
		echo "embra-llama-cpp: shaderc's archive ($(HOST_EMBRA_SHADERC_SOURCE)) was not made from the commit package/embra-shaderc names ($(EMBRA_SHADERC_COMMIT))" >&2; \
		exit 1; }
endef
EMBRA_LLAMA_CPP_PRE_CONFIGURE_HOOKS += EMBRA_LLAMA_CPP_SHADERC_PINS
EMBRA_LLAMA_CPP_BUILD_OPTS += --target ggml-vulkan

# The CUDA backend, for NVIDIA's GPUs (package/embra-cuda, its toolkit in the
# host directory). Its kernels are built for the architectures llama.cpp's own
# build names for CUDA 13: machine code for the RTX 30 (86), RTX 40 (89) and
# RTX 50 (120a) series and their workstation cards, and PTX for Turing (75),
# the A100 (80) and the H100 (90), which the driver compiles for the GPU when
# the backend first uses it, as it does for a GPU newer than all of them. The
# aarch64 image has GB10's as well (121a, the GPU of an Arm processor of
# NVIDIA's, which no x86_64 machine has). The fat binary is compressed for
# size. nvcc hands the C++ to the target's own compiler, by which it also
# knows the architecture it builds for, and the map of Buildroot's directory
# reaches it too.
ifeq ($(BR2_PACKAGE_EMBRA_CUDA),y)
EMBRA_LLAMA_CPP_DEPENDENCIES += host-embra-cuda embra-cuda
EMBRA_LLAMA_CPP_CUDA_ARCHITECTURES = 75-virtual;80-virtual;86-real;89-real;90-virtual;120a-real$(if $(BR2_aarch64),;121a-real)
EMBRA_LLAMA_CPP_CONF_OPTS += \
	-DGGML_CUDA=ON \
	-DCMAKE_CUDA_COMPILER=$(HOST_DIR)/cuda/bin/nvcc \
	-DCUDAToolkit_ROOT=$(HOST_DIR)/cuda \
	-DCMAKE_CUDA_HOST_COMPILER=$(TARGET_CXX) \
	-DCMAKE_CUDA_ARCHITECTURES="$(EMBRA_LLAMA_CPP_CUDA_ARCHITECTURES)" \
	-DGGML_CUDA_COMPRESSION_MODE=size \
	-DCMAKE_CUDA_FLAGS="-Xcompiler=$(EMBRAOS_BUILD_DIR_MAP)"
EMBRA_LLAMA_CPP_BUILD_OPTS += --target ggml-cuda
endif

EMBRA_LLAMA_CPP_BIN = $(@D)/buildroot-build/bin
EMBRA_LLAMA_CPP_LICENSES = $(TARGET_DIR)/usr/share/licenses/llama.cpp

# The files the server runs on and no other: the launcher, the libraries it
# is linked against (each with the link its soname names, never the
# unversioned one a build links through), and the CPU backends. cmake's own
# install wants every target built and brings headers and build files. The
# backends' directory is written whole: a backend a later release drops must
# not ride on from the release before. The licence texts travel with the
# binaries: llama.cpp's, those of the code it vendors that ask for it (Wuffs
# reads an image's file for the model), and the one llama.cpp keeps for the
# shader compiler inside the Vulkan backend.
define EMBRA_LLAMA_CPP_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(EMBRA_LLAMA_CPP_BIN)/llama-server $(TARGET_DIR)/usr/bin/llama-server
	$(INSTALL) -D -m 0755 $(EMBRA_LLAMA_CPP_BIN)/libllama-server-impl.so $(TARGET_DIR)/usr/lib/libllama-server-impl.so
	for lib in ggml-base ggml llama llama-common mtmd; do \
		cp -a $(EMBRA_LLAMA_CPP_BIN)/lib$$lib.so.* $(TARGET_DIR)/usr/lib/ || exit 1; \
	done
	rm -rf $(TARGET_DIR)/usr/lib/llama-cpp
	mkdir -p $(TARGET_DIR)/usr/lib/llama-cpp
	$(INSTALL) -m 0755 -t $(TARGET_DIR)/usr/lib/llama-cpp $(EMBRA_LLAMA_CPP_BIN)/libggml-cpu-*.so
	$(INSTALL) -m 0755 -t $(TARGET_DIR)/usr/lib/llama-cpp $(EMBRA_LLAMA_CPP_BIN)/libggml-vulkan.so
	$(if $(BR2_PACKAGE_EMBRA_CUDA),$(INSTALL) -m 0755 -t $(TARGET_DIR)/usr/lib/llama-cpp $(EMBRA_LLAMA_CPP_BIN)/libggml-cuda.so)
	rm -rf $(EMBRA_LLAMA_CPP_LICENSES)
	$(INSTALL) -D -m 0644 $(@D)/LICENSE $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE
	$(INSTALL) -D -m 0644 $(@D)/vendor/cpp-httplib/LICENSE $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE-cpp-httplib
	$(INSTALL) -D -m 0644 $(@D)/licenses/LICENSE-jsonhpp $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE-nlohmann-json
	$(INSTALL) -D -m 0644 $(@D)/vendor/hash/xxhash/LICENSE $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE-xxhash
	$(INSTALL) -D -m 0644 $(@D)/vendor/hash/rotate-bits/LICENSE.md $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE-rotate-bits
	$(INSTALL) -D -m 0644 $(@D)/vendor/wuffs/LICENSE $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE-wuffs
	$(INSTALL) -D -m 0644 $(@D)/licenses/LICENSE-shaderc $(EMBRA_LLAMA_CPP_LICENSES)/LICENSE-shaderc
endef

$(eval $(cmake-package))
