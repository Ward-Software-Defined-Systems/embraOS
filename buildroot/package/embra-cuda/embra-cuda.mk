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
# embra-cuda.hash. Buildroot stops the build at an archive whose sha256 is not
# the hash file's. To move the pin: read the release's redistrib file, set the
# parts' versions and the hash file's lines, rebuild.
#
# The host's toolkit is laid out as nvcc's own profile (bin/nvcc.profile) and
# CMake's FindCUDAToolkit look for one when the target is another system:
# $(HOST_DIR)/cuda/bin (nvcc and the programs it runs), $(HOST_DIR)/cuda/nvvm
# (cicc and libdevice), and the target's headers and libraries under
# targets/x86_64-linux, with the stubs of the driver's library and of
# cuBLAS's. cuBLAS's static libraries, 960 MiB of its archive, are left out:
# the backend links cuBLAS's shared libraries. The runtime's static library
# stays: CMake's check of the CUDA compiler links it.
#
# CUDA's compiler is an x86_64 program, so CUDA builds on an x86_64 build host
# alone (Config.in). The image carries libcudart, libcublas and libcublasLt
# with NVIDIA's licence text, which every part of the toolkit carries alike;
# REDISTRIBUTE = NO, as for NVIDIA's driver.
#
################################################################################

EMBRA_CUDA_VERSION = 13.5.0
EMBRA_CUDA_REDIST = https://developer.download.nvidia.com/compute/cuda/redist

# <part>:<version>, as redistrib_13.5.0.json names them: the image's parts,
# then the build host's, which are those, the compiler's and NVML's header
# (the backend includes nvml.h, and opens the driver's libnvidia-ml.so.1
# when it runs).
EMBRA_CUDA_TARGET_PARTS = \
	cuda_cudart:13.5.37 \
	libcublas:13.10.0.20
EMBRA_CUDA_HOST_PARTS = \
	$(EMBRA_CUDA_TARGET_PARTS) \
	cuda_nvcc:13.5.37 \
	libnvvm:13.5.37 \
	cuda_crt:13.5.37 \
	cccl:13.3.5.0.6 \
	cuda_nvml_dev:13.5.37

embra_cuda_part = $(firstword $(subst :, ,$(1)))
embra_cuda_archive = $(call embra_cuda_part,$(1))-linux-x86_64-$(lastword $(subst :, ,$(1)))-archive.tar.xz
embra_cuda_url = $(EMBRA_CUDA_REDIST)/$(call embra_cuda_part,$(1))/linux-x86_64/$(call embra_cuda_archive,$(1))

EMBRA_CUDA_SITE = $(EMBRA_CUDA_REDIST)/cuda_cudart/linux-x86_64
EMBRA_CUDA_SOURCE = $(call embra_cuda_archive,$(firstword $(EMBRA_CUDA_TARGET_PARTS)))
EMBRA_CUDA_EXTRA_DOWNLOADS = $(foreach p,$(wordlist 2,99,$(EMBRA_CUDA_TARGET_PARTS)),$(call embra_cuda_url,$(p)))
HOST_EMBRA_CUDA_EXTRA_DOWNLOADS = $(foreach p,$(wordlist 2,99,$(EMBRA_CUDA_HOST_PARTS)),$(call embra_cuda_url,$(p)))
EMBRA_CUDA_LICENSE = CUDA Toolkit EULA
EMBRA_CUDA_LICENSE_FILES = cuda_cudart/LICENSE
EMBRA_CUDA_REDISTRIBUTE = NO

# embra_cuda_unpack <parts>: each part's archive into a directory of its
# name, cuBLAS's static libraries left out.
define embra_cuda_unpack
	$(foreach p,$(1),\
		mkdir -p $(@D)/$(call embra_cuda_part,$(p))$(sep)\
		$(XZCAT) $(EMBRA_CUDA_DL_DIR)/$(call embra_cuda_archive,$(p)) | \
			$(TAR) --strip-components=1 -C $(@D)/$(call embra_cuda_part,$(p)) \
			--exclude='libcublas*_static.a' --no-same-owner $(TAR_OPTIONS) -$(sep))
endef
EMBRA_CUDA_EXTRACT_CMDS = $(call embra_cuda_unpack,$(EMBRA_CUDA_TARGET_PARTS))
HOST_EMBRA_CUDA_EXTRACT_CMDS = $(call embra_cuda_unpack,$(EMBRA_CUDA_HOST_PARTS))

HOST_EMBRA_CUDA_ROOT = $(HOST_DIR)/cuda
HOST_EMBRA_CUDA_TARGET_DIR = $(HOST_EMBRA_CUDA_ROOT)/targets/x86_64-linux

# The compiler and cicc where nvcc's profile has them, every part's headers
# and libraries for the target, and the links of a toolkit's own layout.
define HOST_EMBRA_CUDA_INSTALL_CMDS
	rm -rf $(HOST_EMBRA_CUDA_ROOT)
	mkdir -p $(HOST_EMBRA_CUDA_TARGET_DIR)/include $(HOST_EMBRA_CUDA_TARGET_DIR)/lib
	cp -a $(@D)/cuda_nvcc/bin $(HOST_EMBRA_CUDA_ROOT)/bin
	cp -a $(@D)/libnvvm/nvvm $(HOST_EMBRA_CUDA_ROOT)/nvvm
	$(foreach p,$(EMBRA_CUDA_HOST_PARTS),\
		for d in include lib; do \
			if [ -d $(@D)/$(call embra_cuda_part,$(p))/$$d ]; then \
				cp -a $(@D)/$(call embra_cuda_part,$(p))/$$d/. $(HOST_EMBRA_CUDA_TARGET_DIR)/$$d/ || exit 1; \
			fi; \
		done$(sep))
	ln -sfn targets/x86_64-linux/include $(HOST_EMBRA_CUDA_ROOT)/include
	ln -sfn targets/x86_64-linux/lib $(HOST_EMBRA_CUDA_ROOT)/lib64
endef

# The runtime and cuBLAS with the links their sonames name, and the licence.
define EMBRA_CUDA_INSTALL_TARGET_CMDS
	cp -a $(@D)/cuda_cudart/lib/libcudart.so.* $(TARGET_DIR)/usr/lib/
	cp -a $(@D)/libcublas/lib/libcublas.so.* $(@D)/libcublas/lib/libcublasLt.so.* $(TARGET_DIR)/usr/lib/
	$(INSTALL) -D -m 0644 $(@D)/cuda_cudart/LICENSE $(TARGET_DIR)/usr/share/licenses/cuda/LICENSE
endef

$(eval $(generic-package))
$(eval $(host-generic-package))
