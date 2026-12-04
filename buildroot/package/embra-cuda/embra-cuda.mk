################################################################################
#
# embra-cuda
#
# NVIDIA's CUDA for the model server's CUDA backend (package/embra-llama-cpp):
# the compiler with the toolkit's headers and libraries for the build host
# (host-embra-cuda), the runtime and cuBLAS for the image (embra-cuda). CUDA's
# driver library is embra-nvidia's, of the driver branch this CUDA goes with
# (CUDA 13.5 with R620).
#
# The pin is the release below and the redistributable archives NVIDIA
# publishes for it: each part's version in the lists below as NVIDIA's
# redistrib_<release>.json names it, and each archive's sha256 in
# embra-cuda.hash, for the two platforms NVIDIA publishes a part for
# (linux-x86_64, and linux-sbsa, which is aarch64). Buildroot stops the build
# at an archive whose sha256 is not the hash file's. To move the pin: read the
# release's redistrib file, set the parts' versions and the hash file's lines,
# rebuild.
#
# Which archive of a part a build takes:
#
#   part            what it is                                 platform
#   cuda_nvcc       the compiler: programs                     the build host's
#   libnvvm         its back end (cicc): programs              the build host's
#   cuda_cudart     the runtime: libraries, headers            the image's
#   libcublas       cuBLAS: libraries, headers                 the image's
#   cuda_crt        headers the compiled code includes         the image's
#   cccl            headers (Thrust, CUB, libcudacxx)          the image's
#   cuda_nvml_dev   NVML's header and its library's stub       the image's
#
# The host's toolkit is laid out as nvcc's own profile (bin/nvcc.profile) and
# CMake's FindCUDAToolkit look for one when the target is another system:
# $(HOST_DIR)/cuda/bin (nvcc and the programs it runs), $(HOST_DIR)/cuda/nvvm
# (cicc and libdevice), and the image's headers and libraries under
# targets/<name>, with the stubs of the driver's library and of cuBLAS's.
# <name> is what nvcc itself calls the image's architecture, which it takes
# from the C++ compiler it is handed (it has no option for it): x86_64-linux,
# and sbsa-linux for aarch64. The one header of the compiler's own part
# (fatbinary_section.h, which the code nvcc hands the C++ compiler includes)
# goes there too. cuBLAS's static libraries, 960 MiB of its archive, are left
# out: the backend links cuBLAS's shared libraries. The runtime's static
# library stays: CMake's check of the CUDA compiler links it.
#
# Where the build host is of another architecture than the image, the build
# host's own name under targets/ is a link to the image's directory. CMake's
# FindCUDAToolkit asks nvcc for the toolkit's include and library directories
# before the CUDA language is enabled, so before nvcc is handed the image's
# C++ compiler, and nvcc then answers with the build host's name: without the
# link CMake carries a directory that does not exist into every target that
# uses CUDA and stops when it writes the build files.
#
# CUDA's compiler is a program of the build host (Config.in): the x86_64 one
# builds for both images, the aarch64 one for the aarch64 image. The image
# carries libcudart, libcublas and libcublasLt with NVIDIA's licence text,
# which every part of the toolkit carries alike; REDISTRIBUTE = NO, as for
# NVIDIA's driver.
#
################################################################################

EMBRA_CUDA_VERSION = 13.5.0
EMBRA_CUDA_REDIST = https://developer.download.nvidia.com/compute/cuda/redist

# NVIDIA's name for the platform of an architecture as Buildroot names it:
# linux-<architecture>, and linux-sbsa for aarch64.
embra_cuda_platform = linux-$(if $(filter aarch64,$(1)),sbsa,$(1))
EMBRA_CUDA_IMAGE_PLATFORM = $(call embra_cuda_platform,$(call qstrip,$(BR2_ARCH)))
EMBRA_CUDA_HOST_PLATFORM = $(call embra_cuda_platform,$(HOSTARCH))
# An architecture's directory under the host's toolkit, as nvcc names it:
# the image's, and the build host's own.
embra_cuda_name = $(if $(filter aarch64,$(1)),sbsa,$(1))-linux
EMBRA_CUDA_TARGET_NAME = $(call embra_cuda_name,$(call qstrip,$(BR2_ARCH)))
EMBRA_CUDA_HOST_NAME = $(call embra_cuda_name,$(HOSTARCH))

# <part>:<version>, as redistrib_13.5.0.json names them: the parts the image
# carries, the parts of the image's platform (those, the headers, and NVML's
# header with its stub: the backend includes nvml.h, and opens the driver's
# libnvidia-ml.so.1 when it runs), and the compiler's, of the build host's.
EMBRA_CUDA_TARGET_PARTS = \
	cuda_cudart:13.5.37 \
	libcublas:13.10.0.20
EMBRA_CUDA_IMAGE_PARTS = \
	$(EMBRA_CUDA_TARGET_PARTS) \
	cuda_crt:13.5.37 \
	cccl:13.3.5.0.6 \
	cuda_nvml_dev:13.5.37
EMBRA_CUDA_COMPILER_PARTS = \
	cuda_nvcc:13.5.37 \
	libnvvm:13.5.37

# embra_cuda_archive <part>:<version>,<platform>; embra_cuda_url the same.
embra_cuda_part = $(firstword $(subst :, ,$(1)))
embra_cuda_archive = $(call embra_cuda_part,$(1))-$(2)-$(lastword $(subst :, ,$(1)))-archive.tar.xz
embra_cuda_url = $(EMBRA_CUDA_REDIST)/$(call embra_cuda_part,$(1))/$(2)/$(call embra_cuda_archive,$(1),$(2))

EMBRA_CUDA_SITE = $(EMBRA_CUDA_REDIST)/cuda_cudart/$(EMBRA_CUDA_IMAGE_PLATFORM)
EMBRA_CUDA_SOURCE = $(call embra_cuda_archive,$(firstword $(EMBRA_CUDA_TARGET_PARTS)),$(EMBRA_CUDA_IMAGE_PLATFORM))
EMBRA_CUDA_EXTRA_DOWNLOADS = \
	$(foreach p,$(wordlist 2,99,$(EMBRA_CUDA_TARGET_PARTS)),$(call embra_cuda_url,$(p),$(EMBRA_CUDA_IMAGE_PLATFORM)))
HOST_EMBRA_CUDA_EXTRA_DOWNLOADS = \
	$(foreach p,$(wordlist 2,99,$(EMBRA_CUDA_IMAGE_PARTS)),$(call embra_cuda_url,$(p),$(EMBRA_CUDA_IMAGE_PLATFORM))) \
	$(foreach p,$(EMBRA_CUDA_COMPILER_PARTS),$(call embra_cuda_url,$(p),$(EMBRA_CUDA_HOST_PLATFORM)))
EMBRA_CUDA_LICENSE = CUDA Toolkit EULA
EMBRA_CUDA_LICENSE_FILES = cuda_cudart/LICENSE
EMBRA_CUDA_REDISTRIBUTE = NO

# embra_cuda_unpack <parts>,<platform>: each part's archive of that platform
# into a directory of the part's name, cuBLAS's static libraries left out.
define embra_cuda_unpack
	$(foreach p,$(1),\
		mkdir -p $(@D)/$(call embra_cuda_part,$(p))$(sep)\
		$(XZCAT) $(EMBRA_CUDA_DL_DIR)/$(call embra_cuda_archive,$(p),$(2)) | \
			$(TAR) --strip-components=1 -C $(@D)/$(call embra_cuda_part,$(p)) \
			--exclude='libcublas*_static.a' --no-same-owner $(TAR_OPTIONS) -$(sep))
endef
EMBRA_CUDA_EXTRACT_CMDS = $(call embra_cuda_unpack,$(EMBRA_CUDA_TARGET_PARTS),$(EMBRA_CUDA_IMAGE_PLATFORM))
define HOST_EMBRA_CUDA_EXTRACT_CMDS
	$(call embra_cuda_unpack,$(EMBRA_CUDA_IMAGE_PARTS),$(EMBRA_CUDA_IMAGE_PLATFORM))
	$(call embra_cuda_unpack,$(EMBRA_CUDA_COMPILER_PARTS),$(EMBRA_CUDA_HOST_PLATFORM))
endef

HOST_EMBRA_CUDA_ROOT = $(HOST_DIR)/cuda
HOST_EMBRA_CUDA_TARGET_DIR = $(HOST_EMBRA_CUDA_ROOT)/targets/$(EMBRA_CUDA_TARGET_NAME)

# The compiler and cicc where nvcc's profile has them, the compiler's own
# header and the headers and libraries of the image's parts under the image's
# name, the links of a toolkit's own layout, and the build host's name as a
# link to the image's where the two differ.
define HOST_EMBRA_CUDA_INSTALL_CMDS
	rm -rf $(HOST_EMBRA_CUDA_ROOT)
	mkdir -p $(HOST_EMBRA_CUDA_TARGET_DIR)/include $(HOST_EMBRA_CUDA_TARGET_DIR)/lib
	cp -a $(@D)/cuda_nvcc/bin $(HOST_EMBRA_CUDA_ROOT)/bin
	cp -a $(@D)/libnvvm/nvvm $(HOST_EMBRA_CUDA_ROOT)/nvvm
	cp -a $(@D)/cuda_nvcc/include/. $(HOST_EMBRA_CUDA_TARGET_DIR)/include/
	$(foreach p,$(EMBRA_CUDA_IMAGE_PARTS),\
		for d in include lib; do \
			if [ -d $(@D)/$(call embra_cuda_part,$(p))/$$d ]; then \
				cp -a $(@D)/$(call embra_cuda_part,$(p))/$$d/. $(HOST_EMBRA_CUDA_TARGET_DIR)/$$d/ || exit 1; \
			fi; \
		done$(sep))
	ln -sfn targets/$(EMBRA_CUDA_TARGET_NAME)/include $(HOST_EMBRA_CUDA_ROOT)/include
	ln -sfn targets/$(EMBRA_CUDA_TARGET_NAME)/lib $(HOST_EMBRA_CUDA_ROOT)/lib64
	$(if $(filter-out $(EMBRA_CUDA_TARGET_NAME),$(EMBRA_CUDA_HOST_NAME)),ln -sfn $(EMBRA_CUDA_TARGET_NAME) $(HOST_EMBRA_CUDA_ROOT)/targets/$(EMBRA_CUDA_HOST_NAME))
endef

# The runtime and cuBLAS with the links their sonames name, and the licence.
define EMBRA_CUDA_INSTALL_TARGET_CMDS
	cp -a $(@D)/cuda_cudart/lib/libcudart.so.* $(TARGET_DIR)/usr/lib/
	cp -a $(@D)/libcublas/lib/libcublas.so.* $(@D)/libcublas/lib/libcublasLt.so.* $(TARGET_DIR)/usr/lib/
	$(INSTALL) -D -m 0644 $(@D)/cuda_cudart/LICENSE $(TARGET_DIR)/usr/share/licenses/cuda/LICENSE
endef

$(eval $(generic-package))
$(eval $(host-generic-package))
