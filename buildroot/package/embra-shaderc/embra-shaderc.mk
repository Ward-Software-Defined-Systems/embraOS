################################################################################
#
# embra-shaderc
#
# shaderc's glslc for the build host: llama.cpp's Vulkan backend compiles its
# compute shaders into SPIR-V with it (find_package(Vulkan COMPONENTS glslc))
# and asks it which extensions it knows. Buildroot 2026.02 packages no
# shaderc; its glslang comes as a Python module for Mesa, and that module's
# glslangValidator takes other flags than glslc.
#
# The pin is shaderc's tag below and the commits its DEPS file names at that
# tag for glslang, SPIRV-Tools and SPIRV-Headers (the three lines after it),
# each archive's sha256 in embra-shaderc.hash. The three are unpacked where
# shaderc's build looks for them (third_party/). glslc alone is built and
# installed into the host directory: no tests, no examples, no library; no
# file of it reaches the image. To move the pin: take the tag's DEPS file,
# set the four lines, put the four archives' sha256 on the hash file's lines.
#
################################################################################

EMBRA_SHADERC_VERSION = 2026.4
EMBRA_SHADERC_SITE = $(call github,google,shaderc,v$(EMBRA_SHADERC_VERSION))
EMBRA_SHADERC_GLSLANG = e1b562a8bed273a02f30b59b66a5d499793cede5
EMBRA_SHADERC_SPIRV_TOOLS = ef96ed763b43b59b33b31b362f09a02b729fa1c9
EMBRA_SHADERC_SPIRV_HEADERS = 04fd3caa1e8267e4d95c806cad901181728e1006
EMBRA_SHADERC_LICENSE = Apache-2.0 (shaderc, SPIRV-Tools), BSD-3-Clause, BSD-2-Clause, MIT, Apache-2.0 (glslang), MIT (SPIRV-Headers)
EMBRA_SHADERC_LICENSE_FILES = LICENSE

HOST_EMBRA_SHADERC_EXTRA_DOWNLOADS = \
	https://github.com/KhronosGroup/glslang/archive/$(EMBRA_SHADERC_GLSLANG).tar.gz \
	https://github.com/KhronosGroup/SPIRV-Tools/archive/$(EMBRA_SHADERC_SPIRV_TOOLS).tar.gz \
	https://github.com/KhronosGroup/SPIRV-Headers/archive/$(EMBRA_SHADERC_SPIRV_HEADERS).tar.gz
HOST_EMBRA_SHADERC_DEPENDENCIES = host-python3
HOST_EMBRA_SHADERC_SUPPORTS_IN_SOURCE_BUILD = NO

# The three sources where shaderc's third_party/CMakeLists.txt looks.
define HOST_EMBRA_SHADERC_THIRD_PARTY
	$(foreach d,glslang:$(EMBRA_SHADERC_GLSLANG) spirv-tools:$(EMBRA_SHADERC_SPIRV_TOOLS) spirv-headers:$(EMBRA_SHADERC_SPIRV_HEADERS),\
		mkdir -p $(@D)/third_party/$(firstword $(subst :, ,$(d)))$(sep)\
		$(TAR) -xzf $(HOST_EMBRA_SHADERC_DL_DIR)/$(lastword $(subst :, ,$(d))).tar.gz \
			-C $(@D)/third_party/$(firstword $(subst :, ,$(d))) --strip-components=1$(sep))
endef
HOST_EMBRA_SHADERC_POST_EXTRACT_HOOKS += HOST_EMBRA_SHADERC_THIRD_PARTY

# SHADERC_SKIP_INSTALL stays off: with it on, shaderc skips SPIRV-Tools'
# install rules but turns glslang's on (it hands glslang a generator
# expression, `$<NOT:ON>`, which CMake's if() reads as true), and the
# configuration stops on glslang's export naming SPIRV-Tools-opt. No install
# rule runs either way: the install below copies glslc alone.
HOST_EMBRA_SHADERC_CONF_OPTS = \
	-DSHADERC_SKIP_TESTS=ON \
	-DSHADERC_SKIP_EXAMPLES=ON \
	-DSHADERC_SKIP_COPYRIGHT_CHECK=ON \
	-DSHADERC_ENABLE_WERROR_COMPILE=OFF \
	-DSPIRV_SKIP_TESTS=ON \
	-DSPIRV_SKIP_EXECUTABLES=ON \
	-DSPIRV_WERROR=OFF \
	-DENABLE_GLSLANG_BINARIES=OFF \
	-DGLSLANG_TESTS=OFF \
	-DBUILD_TESTING=OFF

HOST_EMBRA_SHADERC_BUILD_OPTS = --target glslc_exe

define HOST_EMBRA_SHADERC_INSTALL_CMDS
	$(INSTALL) -D -m 0755 $(HOST_EMBRA_SHADERC_BUILDDIR)/glslc/glslc $(HOST_DIR)/bin/glslc
endef

$(eval $(host-cmake-package))
