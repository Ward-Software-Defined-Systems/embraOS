################################################################################
#
# embra-shaderc
#
# Shaderc's sources, for the Vulkan backend of the model server: llama.cpp
# builds the shader compiler into that backend, which compiles its compute
# shaders on the machine it runs on, and takes the compiler's sources from a
# directory it is handed (GGML_VULKAN_SHADERC_SOURCE_DIR, which
# package/embra-llama-cpp sets to this package's). Left to itself its build
# would fetch them. Buildroot 2026.02 packages no shaderc. Nothing is built
# or installed here: llama.cpp's build compiles the four sources for the
# image, with the image's compiler and flags, and no file of this package
# reaches the image but inside that backend.
#
# The pin is shaderc's tag below, the commit that tag names, and the commits
# its DEPS file names at that tag for glslang, SPIRV-Tools and SPIRV-Headers
# (the four lines after the tag), each archive's sha256 in
# embra-shaderc.hash. The three are unpacked where shaderc's build looks for
# them (third_party/). They are the four sources llama.cpp's own list names
# (ggml/src/ggml-vulkan/cmake/shaderc/sources.json), and embra-llama-cpp's
# build stops when they are not (EMBRA_LLAMA_CPP_SHADERC_PINS). To move the
# pin: take the four from that list in the llama.cpp the server is built
# from, set the five lines, put the four archives' sha256 on the hash file's
# lines.
#
################################################################################

EMBRA_SHADERC_VERSION = 2026.4
EMBRA_SHADERC_SITE = $(call github,google,shaderc,v$(EMBRA_SHADERC_VERSION))
EMBRA_SHADERC_COMMIT = b64fd42c4a2a9d501c47aca5d3571f7673a5e9cc
EMBRA_SHADERC_GLSLANG = e1b562a8bed273a02f30b59b66a5d499793cede5
EMBRA_SHADERC_SPIRV_TOOLS = ef96ed763b43b59b33b31b362f09a02b729fa1c9
EMBRA_SHADERC_SPIRV_HEADERS = 04fd3caa1e8267e4d95c806cad901181728e1006
EMBRA_SHADERC_LICENSE = Apache-2.0 (shaderc, SPIRV-Tools), BSD-3-Clause, BSD-2-Clause, MIT, Apache-2.0 (glslang), MIT (SPIRV-Headers)
EMBRA_SHADERC_LICENSE_FILES = LICENSE

HOST_EMBRA_SHADERC_EXTRA_DOWNLOADS = \
	https://github.com/KhronosGroup/glslang/archive/$(EMBRA_SHADERC_GLSLANG).tar.gz \
	https://github.com/KhronosGroup/SPIRV-Tools/archive/$(EMBRA_SHADERC_SPIRV_TOOLS).tar.gz \
	https://github.com/KhronosGroup/SPIRV-Headers/archive/$(EMBRA_SHADERC_SPIRV_HEADERS).tar.gz

# The three sources where shaderc's third_party/CMakeLists.txt looks.
define HOST_EMBRA_SHADERC_THIRD_PARTY
	$(foreach d,glslang:$(EMBRA_SHADERC_GLSLANG) spirv-tools:$(EMBRA_SHADERC_SPIRV_TOOLS) spirv-headers:$(EMBRA_SHADERC_SPIRV_HEADERS),\
		mkdir -p $(@D)/third_party/$(firstword $(subst :, ,$(d)))$(sep)\
		$(TAR) -xzf $(HOST_EMBRA_SHADERC_DL_DIR)/$(lastword $(subst :, ,$(d))).tar.gz \
			-C $(@D)/third_party/$(firstword $(subst :, ,$(d))) --strip-components=1$(sep))
endef
HOST_EMBRA_SHADERC_POST_EXTRACT_HOOKS += HOST_EMBRA_SHADERC_THIRD_PARTY

$(eval $(host-generic-package))
