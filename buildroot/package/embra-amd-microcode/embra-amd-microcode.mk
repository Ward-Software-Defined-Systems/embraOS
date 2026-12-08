################################################################################
#
# embra-amd-microcode
#
# AMD's processor microcode at a release of linux-firmware later than the one
# Buildroot's package carries.
#
# Buildroot 2026.02's linux-firmware is 20251011. Its amd-ucode family has
# microcode for two of AMD's family 1Ah processors, both EPYC (models 02h and
# 11h), and for none of the Ryzen ones. The kernel this image pins turns
# RDSEED off on a family 1Ah processor whose microcode is older than the
# revision in which AMD fixed the instruction (arch/x86/kernel/cpu/amd.c,
# zen5_rdseed_microcode: its 16- and 32-bit forms can return zero and say it
# is a random value), and says so at the emergency level at every boot. A
# Ryzen AI Max+ 395 (family 1Ah, model 70h) whose firmware loads 0x0b700034
# is such a processor: the kernel wants 0x0b700037. The release named below
# carries 0x0b700037 for it and microcode for AMD's other family 1Ah
# processors (linux-firmware has had them since 20251125). The files of the
# older families are 20251011's byte for byte, but family 19h's, which adds
# a second patch for three EPYC models.
#
# The pin is the version below and the hash file's lines: each file of the
# release's amd-ucode directory (the microcode, AMD's signature of each file,
# the README that lists the patches) and AMD's licence text of that release.
# That text is not the one of 20251011 (its copyright line ends in another
# year), and AMD's licence asks for its text with every copy: the recipe
# installs it under /usr/share/licenses/amd-microcode, which post_build.sh
# (it writes linux-firmware's texts from Buildroot's release) leaves alone.
# The files are fetched one by one from linux-firmware's own repository at
# the release's tag: the release's archive is 600 MB for 300 kB of files.
# Buildroot stops the build at a file whose sha256 is not the hash file's.
#
# The directory is written whole: post_build.sh packs every microcode_amd*.bin
# in it into /boot/ucode.cpio, and a file of the package's release must not
# ride on beside the pinned ones. The kernel reads the microcode from that
# archive alone, at its first instructions; nothing loads microcode later.
#
# scripts/lib/image-common.sh reads the files' names and sha256 from the hash
# file and rejects an image whose /lib/firmware/amd-ucode does not hold
# exactly them, or whose AMD licence text is not that release's
# (assert_amd_microcode): keep the hash file's form.
#
# Before a move: compare the two releases' README (the patches each file
# carries), take the licence's line with the files' when its text changed,
# then set the tag below and the hash file's lines.
#
################################################################################

EMBRA_AMD_MICROCODE_VERSION = 20261124
EMBRA_AMD_MICROCODE_TREE = https://gitlab.com/kernel-firmware/linux-firmware/-/raw/$(EMBRA_AMD_MICROCODE_VERSION)
EMBRA_AMD_MICROCODE_SITE = $(EMBRA_AMD_MICROCODE_TREE)/amd-ucode

# The release's amd-ucode directory, as the kernel's loader and AMD name its
# files.
EMBRA_AMD_MICROCODE_FILES = \
	microcode_amd.bin \
	microcode_amd.bin.asc \
	microcode_amd_fam15h.bin \
	microcode_amd_fam15h.bin.asc \
	microcode_amd_fam16h.bin \
	microcode_amd_fam16h.bin.asc \
	microcode_amd_fam17h.bin \
	microcode_amd_fam17h.bin.asc \
	microcode_amd_fam19h.bin \
	microcode_amd_fam19h.bin.asc \
	microcode_amd_fam1ah.bin \
	microcode_amd_fam1ah.bin.asc \
	README

EMBRA_AMD_MICROCODE_SOURCE = microcode_amd.bin
EMBRA_AMD_MICROCODE_EXTRA_DOWNLOADS = \
	$(filter-out $(EMBRA_AMD_MICROCODE_SOURCE),$(EMBRA_AMD_MICROCODE_FILES)) \
	$(EMBRA_AMD_MICROCODE_TREE)/LICENSES/LICENSE.amd-ucode
EMBRA_AMD_MICROCODE_LICENSE = PROPRIETARY
EMBRA_AMD_MICROCODE_LICENSE_FILES = LICENSE.amd-ucode
EMBRA_AMD_MICROCODE_DEPENDENCIES = linux-firmware

# No archive: the downloads are the files themselves.
define EMBRA_AMD_MICROCODE_EXTRACT_CMDS
	cp $(addprefix $(EMBRA_AMD_MICROCODE_DL_DIR)/,$(EMBRA_AMD_MICROCODE_FILES) LICENSE.amd-ucode) $(@D)/
endef

define EMBRA_AMD_MICROCODE_INSTALL_TARGET_CMDS
	rm -rf $(TARGET_DIR)/lib/firmware/amd-ucode
	$(foreach f,$(EMBRA_AMD_MICROCODE_FILES),\
		$(INSTALL) -D -m 0644 $(@D)/$(f) \
			$(TARGET_DIR)/lib/firmware/amd-ucode/$(f)$(sep))
	$(INSTALL) -D -m 0644 $(@D)/LICENSE.amd-ucode \
		$(TARGET_DIR)/usr/share/licenses/amd-microcode/LICENSE.amd-ucode
endef

$(eval $(generic-package))
