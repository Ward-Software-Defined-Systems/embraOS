//! What a virtual machine's own GPU offers its guest.
//!
//! A hypervisor's virtual GPU binds its kernel driver whether or not the host
//! lets the guest use its GPU: a virtio-gpu without virgl and VMware's SVGA
//! with 3D switched off are the same `virtio_gpu` and `vmwgfx` as with it.
//! Mesa's drivers for the two ask the card before they take it and refuse one
//! that offers nothing, so a program sent to such a card on Mesa's GPU driver
//! does not come up. embrad asks the same questions first, each through the
//! driver's own request, and goes by Mesa's rules:
//!
//! - **virtio-gpu** (`DRM_IOCTL_VIRTGPU_GETPARAM`, the kernel's
//!   `include/uapi/drm/virtgpu_drm.h`). OpenGL through virgl: the device has
//!   the 3D feature, and where it has contexts of a kind (`CONTEXT_INIT`) the
//!   host lists a virgl capability set (Mesa's `virgl_drm_winsys.c`). Vulkan
//!   through Venus: the 3D feature, the fixed capability query, blob resources
//!   the guest can map, contexts of a kind, and Venus's capability set
//!   (`vn_renderer_virtgpu.c`).
//! - **VMware's SVGA** (`DRM_IOCTL_VMW_GET_PARAM`, `vmwgfx_drm.h`). OpenGL:
//!   the device says 3D is on (`DRM_VMW_PARAM_3D`, Mesa's
//!   `vmw_screen_ioctl.c`). It offers a guest no Vulkan.
//!
//! Which card is one of the two is read in two steps. sysfs names the driver
//! of the card's device ([`Kind::of_driver`]): VMware's is `vmwgfx`, and a
//! virtio-gpu's DRM device hangs on its transport's device (the kernel's
//! `virtio_gpu_probe`), so sysfs names `virtio-pci` or `virtio-mmio` there and
//! never `virtio_gpu`. The node itself then names its DRM driver
//! (`DRM_IOCTL_VERSION`), and only a node that answers `virtio_gpu` or
//! `vmwgfx` is sent that driver's own request: a driver's requests share
//! their numbers with every other driver's.
//!
//! `libc` 0.2 defines none of the three requests; the numbers and the
//! structures are the kernel's. All three are allowed on a render node, which
//! is where they are made: opening a card's own node would make the caller
//! its master. They change nothing, and the driver answers from what it
//! learnt when it bound.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;

/// `DRM_IOWR(0x00, struct drm_version)` (`include/uapi/drm/drm.h`): 64 bytes
/// on the 64-bit machines embraOS runs on.
const DRM_IOCTL_VERSION: libc::c_ulong = 0xC040_6400;
/// `DRM_IOWR(DRM_COMMAND_BASE + DRM_VIRTGPU_GETPARAM, struct
/// drm_virtgpu_getparam)`: direction read and write, 16 bytes, type `d`,
/// number 0x40 + 0x03.
const DRM_IOCTL_VIRTGPU_GETPARAM: libc::c_ulong = 0xC010_6443;
/// `DRM_IOWR(DRM_COMMAND_BASE + DRM_VMW_GET_PARAM, struct
/// drm_vmw_getparam_arg)`: 16 bytes, number 0x40 + 0.
const DRM_IOCTL_VMW_GET_PARAM: libc::c_ulong = 0xC010_6440;

/// `VIRTGPU_PARAM_*`.
const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
const VIRTGPU_PARAM_HOST_VISIBLE: u64 = 4;
const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;
/// `VIRTIO_GPU_CAPSET_*` (`include/uapi/linux/virtio_gpu.h`): the kernel's
/// mask has bit `1 << id` for each set the host lists.
const CAPSET_VIRGL: u32 = 1;
const CAPSET_VIRGL2: u32 = 2;
const CAPSET_VENUS: u32 = 4;
/// `DRM_VMW_PARAM_3D`.
const DRM_VMW_PARAM_3D: u32 = 2;

/// `struct drm_version`: the caller gives a buffer and its length for each of
/// the three texts, and the kernel fills what fits and writes the text's own
/// length back. Only the name is asked for here.
#[repr(C)]
struct DrmVersion {
    major: libc::c_int,
    minor: libc::c_int,
    patch: libc::c_int,
    name_len: usize,
    name: *mut libc::c_char,
    date_len: usize,
    date: *mut libc::c_char,
    desc_len: usize,
    desc: *mut libc::c_char,
}

/// `struct drm_virtgpu_getparam`: `value` is a pointer to the `int` the
/// kernel writes.
#[repr(C)]
struct VirtgpuGetparam {
    param: u64,
    value: u64,
}

/// `struct drm_vmw_getparam_arg`.
#[repr(C)]
struct VmwGetparam {
    value: u64,
    param: u32,
    pad64: u32,
}

/// A virtual GPU that is asked what it offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// virtio-gpu: QEMU's, Parallels'.
    VirtioGpu,
    /// VMware's SVGA: ESXi, Workstation, Fusion.
    Vmware,
}

impl Kind {
    /// The kind a card may be, by the driver of its device as sysfs names
    /// it; `None` for any other card. A virtio-gpu's device is its
    /// transport's (the module's comment), and the kernel has no other DRM
    /// driver on a virtio transport; [`ask`] has the node confirm it.
    pub fn of_driver(driver: &str) -> Option<Kind> {
        match driver {
            "virtio-pci" | "virtio-mmio" => Some(Kind::VirtioGpu),
            "vmwgfx" => Some(Kind::Vmware),
            _ => None,
        }
    }

    /// The DRM driver's own name, as a node of it answers `DRM_IOCTL_VERSION`.
    fn drm_name(self) -> &'static str {
        match self {
            Kind::VirtioGpu => "virtio_gpu",
            Kind::Vmware => "vmwgfx",
        }
    }
}

/// What a virtual GPU offers its guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Offer {
    /// OpenGL drawn by the host's GPU.
    pub gl: bool,
    /// Vulkan run by the host's GPU.
    pub vulkan: bool,
}

impl Offer {
    /// The offer in words, as the log, the record and `/status` say it:
    /// `OpenGL through virgl and no Vulkan`.
    pub fn words(self, kind: Kind) -> String {
        match (kind, self.gl, self.vulkan) {
            (Kind::VirtioGpu, true, true) => "OpenGL through virgl and Vulkan through Venus",
            (Kind::VirtioGpu, true, false) => "OpenGL through virgl and no Vulkan",
            (Kind::VirtioGpu, false, true) => "Vulkan through Venus and no OpenGL",
            (Kind::VirtioGpu, false, false) => "no 3D (the hypervisor gives this virtio-gpu no virgl)",
            (Kind::Vmware, true, _) => "OpenGL and no Vulkan (3D acceleration is on for this virtual machine)",
            (Kind::Vmware, false, _) => "no 3D (3D acceleration is off for this virtual machine)",
        }
        .to_string()
    }
}

/// What [`ask`] needs of a node: the name of its DRM driver, and a parameter
/// of each of the two drivers. A file is a node; a test has one of its own.
trait Node {
    fn driver(&self) -> io::Result<String>;
    fn virtgpu(&self, param: u64) -> io::Result<u32>;
    fn vmw(&self, param: u32) -> io::Result<u64>;
}

/// Asks the card whose render node is `render_node` (`/dev/dri/renderD128`).
/// An error is the node's or the first question's: a node that cannot be
/// opened, a node whose DRM driver is not `kind`'s (it is sent no request of
/// that driver's), a driver that refuses the request.
pub fn ask(kind: Kind, render_node: &Path) -> io::Result<Offer> {
    ask_node(kind, &OpenOptions::new().read(true).write(true).open(render_node)?)
}

/// [`ask`], of a node that is open.
fn ask_node(kind: Kind, node: &impl Node) -> io::Result<Offer> {
    let driver = node.driver()?;
    if driver != kind.drm_name() {
        return Err(io::Error::other(format!("its DRM driver is {driver}, not {}", kind.drm_name())));
    }
    match kind {
        Kind::VirtioGpu => {
            let has_3d = node.virtgpu(VIRTGPU_PARAM_3D_FEATURES)?;
            Ok(virtio_offer(|param| if param == VIRTGPU_PARAM_3D_FEATURES { Some(has_3d) } else { node.virtgpu(param).ok() }))
        }
        Kind::Vmware => Ok(vmware_offer(node.vmw(DRM_VMW_PARAM_3D)?)),
    }
}

/// virtio-gpu's offer from its parameters: `param` gives a parameter's
/// value, or `None` for one the kernel does not answer, which counts as 0
/// as it does for Mesa.
fn virtio_offer(param: impl Fn(u64) -> Option<u32>) -> Offer {
    let on = |p: u64| param(p).unwrap_or(0) != 0;
    let sets = param(VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS).unwrap_or(0);
    let lists = |set: u32| sets & (1 << set) != 0;
    let has_3d = on(VIRTGPU_PARAM_3D_FEATURES);
    let contexts = on(VIRTGPU_PARAM_CONTEXT_INIT);
    Offer {
        gl: has_3d && (!contexts || lists(CAPSET_VIRGL) || lists(CAPSET_VIRGL2)),
        vulkan: has_3d
            && on(VIRTGPU_PARAM_CAPSET_QUERY_FIX)
            && on(VIRTGPU_PARAM_RESOURCE_BLOB)
            && on(VIRTGPU_PARAM_HOST_VISIBLE)
            && contexts
            && lists(CAPSET_VENUS),
    }
}

/// VMware's offer from `DRM_VMW_PARAM_3D`.
fn vmware_offer(three_d: u64) -> Offer {
    Offer { gl: three_d != 0, vulkan: false }
}

impl Node for File {
    fn driver(&self) -> io::Result<String> {
        let mut name = [0 as libc::c_char; 64];
        let mut version = DrmVersion {
            major: 0,
            minor: 0,
            patch: 0,
            name_len: name.len(),
            name: name.as_mut_ptr(),
            date_len: 0,
            date: std::ptr::null_mut(),
            desc_len: 0,
            desc: std::ptr::null_mut(),
        };
        // SAFETY: the request reads and writes one `struct drm_version`,
        // which `version` is (`repr(C)`, its size and fields pinned by a
        // test). The kernel writes at most `name_len` bytes through `name`,
        // which is `name`'s length, and nothing through the two null
        // pointers, whose lengths are 0. `name` is alive until the call
        // returns.
        let rc = unsafe { libc::ioctl(self.as_raw_fd(), DRM_IOCTL_VERSION as _, &mut version) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        // The length that comes back is the text's own, which may be more
        // than the buffer took.
        let taken = version.name_len.min(name.len());
        Ok(name.iter().take(taken).map(|c| *c as u8 as char).collect())
    }

    fn virtgpu(&self, param: u64) -> io::Result<u32> {
        let mut value: libc::c_int = 0;
        let mut arg = VirtgpuGetparam { param, value: &mut value as *mut libc::c_int as u64 };
        // SAFETY: the request reads and writes one `struct
        // drm_virtgpu_getparam`, which `arg` is (`repr(C)`, its size pinned
        // by a test), and writes one `int` through the pointer in it, which
        // is `value`, alive until the call returns.
        let rc = unsafe { libc::ioctl(self.as_raw_fd(), DRM_IOCTL_VIRTGPU_GETPARAM as _, &mut arg) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(value as u32)
    }

    fn vmw(&self, param: u32) -> io::Result<u64> {
        let mut arg = VmwGetparam { value: 0, param, pad64: 0 };
        // SAFETY: the request reads and writes one `struct
        // drm_vmw_getparam_arg`, which `arg` is (`repr(C)`, its size pinned
        // by a test).
        let rc = unsafe { libc::ioctl(self.as_raw_fd(), DRM_IOCTL_VMW_GET_PARAM as _, &mut arg) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(arg.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's `_IOC` encoding: direction in the two top bits, the
    /// structure's size in the next fourteen, the type and the number.
    fn iowr(kind: u8, number: u8, size: usize) -> libc::c_ulong {
        (3 << 30) | ((size as libc::c_ulong) << 16) | ((kind as libc::c_ulong) << 8) | number as libc::c_ulong
    }

    /// The three requests are the kernel's: a wrong size or number would hand
    /// the driver garbage, or reach another driver's request.
    #[test]
    fn the_three_requests_and_their_structures_are_the_kernels() {
        assert_eq!(std::mem::size_of::<DrmVersion>(), 64);
        assert_eq!(
            (std::mem::offset_of!(DrmVersion, major), std::mem::offset_of!(DrmVersion, name_len), std::mem::offset_of!(DrmVersion, name)),
            (0, 16, 24)
        );
        assert_eq!((std::mem::offset_of!(DrmVersion, date_len), std::mem::offset_of!(DrmVersion, desc_len), std::mem::offset_of!(DrmVersion, desc)), (32, 48, 56));
        assert_eq!(DRM_IOCTL_VERSION, iowr(b'd', 0x00, std::mem::size_of::<DrmVersion>()));
        assert_eq!(std::mem::size_of::<VirtgpuGetparam>(), 16);
        assert_eq!(std::mem::size_of::<VmwGetparam>(), 16);
        // The fields where the kernel's structures have them: virtio-gpu's
        // parameter comes first, VMware's value does.
        assert_eq!((std::mem::offset_of!(VirtgpuGetparam, param), std::mem::offset_of!(VirtgpuGetparam, value)), (0, 8));
        assert_eq!((std::mem::offset_of!(VmwGetparam, value), std::mem::offset_of!(VmwGetparam, param), std::mem::offset_of!(VmwGetparam, pad64)), (0, 8, 12));
        // DRM_COMMAND_BASE is 0x40; DRM_VIRTGPU_GETPARAM 0x03, DRM_VMW_GET_PARAM 0.
        assert_eq!(DRM_IOCTL_VIRTGPU_GETPARAM, iowr(b'd', 0x40 + 0x03, std::mem::size_of::<VirtgpuGetparam>()));
        assert_eq!(DRM_IOCTL_VMW_GET_PARAM, iowr(b'd', 0x40, std::mem::size_of::<VmwGetparam>()));
        assert_eq!(
            [
                VIRTGPU_PARAM_3D_FEATURES,
                VIRTGPU_PARAM_CAPSET_QUERY_FIX,
                VIRTGPU_PARAM_RESOURCE_BLOB,
                VIRTGPU_PARAM_HOST_VISIBLE,
                VIRTGPU_PARAM_CONTEXT_INIT,
                VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS
            ],
            [1, 2, 3, 4, 6, 7]
        );
        assert_eq!((CAPSET_VIRGL, CAPSET_VIRGL2, CAPSET_VENUS, DRM_VMW_PARAM_3D), (1, 2, 4, 2));
    }

    /// The cards that may be asked are known by the driver sysfs names for
    /// the card's device: a virtio-gpu's is its transport's, never
    /// `virtio_gpu`, which is the name its node answers.
    #[test]
    fn a_virtual_gpu_is_known_by_the_driver_of_its_device_and_named_by_its_node() {
        assert_eq!(Kind::of_driver("virtio-pci"), Some(Kind::VirtioGpu));
        assert_eq!(Kind::of_driver("virtio-mmio"), Some(Kind::VirtioGpu));
        assert_eq!(Kind::of_driver("vmwgfx"), Some(Kind::Vmware));
        for other in ["amdgpu", "i915", "xe", "nvidia", "simple-framebuffer", "bochs-drm", "hyperv_drm", "virtio_gpu", "virtio_net", ""] {
            assert_eq!(Kind::of_driver(other), None, "{other}");
        }
        assert_eq!((Kind::VirtioGpu.drm_name(), Kind::Vmware.drm_name()), ("virtio_gpu", "vmwgfx"));
    }

    /// A virtio-gpu's parameters as a hypervisor sets them.
    fn virtio(params: &[(u64, u32)]) -> Offer {
        let params = params.to_vec();
        virtio_offer(move |p| params.iter().find(|(k, _)| *k == p).map(|(_, v)| *v))
    }

    /// virgl by Mesa's rule: the 3D feature, and on a device with contexts
    /// of a kind a virgl capability set on the host's list.
    #[test]
    fn a_virtio_gpu_offers_opengl_where_mesas_virgl_would_take_it() {
        let no = Offer::default();
        assert_eq!(virtio(&[]), no, "a kernel that answers nothing");
        assert_eq!(virtio(&[(1, 0), (2, 1)]), no, "virtio-gpu without virgl: the capability query alone");
        // What a hypervisor without contexts of a kind gives: 3D and nothing more.
        assert_eq!(virtio(&[(1, 1), (2, 1)]), Offer { gl: true, vulkan: false });
        // With contexts of a kind, a virgl set has to be on the list.
        assert_eq!(virtio(&[(1, 1), (2, 1), (6, 1), (7, 1 << 1)]), Offer { gl: true, vulkan: false });
        assert_eq!(virtio(&[(1, 1), (2, 1), (6, 1), (7, 1 << 2)]), Offer { gl: true, vulkan: false });
        assert_eq!(virtio(&[(1, 1), (2, 1), (6, 1), (7, 1 << 5)]), no, "contexts, and no virgl set among them");
        assert_eq!(virtio(&[(1, 1), (2, 1), (6, 1)]), no, "contexts, and no list");
    }

    /// Venus by Mesa's rule: every one of its five parameters, and its
    /// capability set.
    #[test]
    fn a_virtio_gpu_offers_vulkan_where_mesas_venus_would_take_it() {
        let all: [(u64, u32); 6] = [(1, 1), (2, 1), (3, 1), (4, 1), (6, 1), (7, (1 << 1) | (1 << 2) | (1 << 4))];
        assert_eq!(virtio(&all), Offer { gl: true, vulkan: true });
        for missing in [1u64, 2, 3, 4, 6] {
            let without: Vec<(u64, u32)> = all.iter().copied().filter(|(k, _)| *k != missing).collect();
            assert!(!virtio(&without).vulkan, "without parameter {missing}");
        }
        let no_venus_set: Vec<(u64, u32)> = all.iter().map(|&(k, v)| if k == 7 { (k, (1 << 1) | (1 << 2)) } else { (k, v) }).collect();
        assert_eq!(virtio(&no_venus_set), Offer { gl: true, vulkan: false }, "blobs and contexts, and no Venus set");
        let venus_alone: Vec<(u64, u32)> = all.iter().map(|&(k, v)| if k == 7 { (k, 1 << 4) } else { (k, v) }).collect();
        assert_eq!(virtio(&venus_alone), Offer { gl: false, vulkan: true }, "a host that lists Venus alone");
    }

    /// VMware's SVGA: the one parameter.
    #[test]
    fn vmwares_svga_offers_opengl_where_3d_is_on() {
        assert_eq!(vmware_offer(0), Offer::default());
        assert_eq!(vmware_offer(1), Offer { gl: true, vulkan: false });
    }

    /// What is said of each offer.
    #[test]
    fn an_offer_is_said_in_the_hypervisors_own_words() {
        let offer = |gl, vulkan| Offer { gl, vulkan };
        assert_eq!(offer(true, true).words(Kind::VirtioGpu), "OpenGL through virgl and Vulkan through Venus");
        assert_eq!(offer(true, false).words(Kind::VirtioGpu), "OpenGL through virgl and no Vulkan");
        assert_eq!(offer(false, true).words(Kind::VirtioGpu), "Vulkan through Venus and no OpenGL");
        assert!(offer(false, false).words(Kind::VirtioGpu).starts_with("no 3D"));
        assert!(offer(true, false).words(Kind::Vmware).contains("3D acceleration is on"));
        assert!(offer(false, false).words(Kind::Vmware).contains("3D acceleration is off"));
    }

    /// A node of the test's own: the driver it names, what each driver's
    /// parameters answer, and every request it was sent.
    struct Told {
        driver: &'static str,
        virtgpu: Vec<(u64, u32)>,
        vmw: Option<u64>,
        sent: std::cell::RefCell<Vec<String>>,
    }

    impl Told {
        fn new(driver: &'static str, virtgpu: &[(u64, u32)], vmw: Option<u64>) -> Told {
            Told { driver, virtgpu: virtgpu.to_vec(), vmw, sent: Default::default() }
        }
    }

    impl Node for Told {
        fn driver(&self) -> io::Result<String> {
            Ok(self.driver.to_string())
        }
        fn virtgpu(&self, param: u64) -> io::Result<u32> {
            self.sent.borrow_mut().push(format!("virtgpu {param}"));
            self.virtgpu.iter().find(|(p, _)| *p == param).map(|(_, v)| *v).ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))
        }
        fn vmw(&self, param: u32) -> io::Result<u64> {
            self.sent.borrow_mut().push(format!("vmw {param}"));
            self.vmw.ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))
        }
    }

    /// A node is asked its DRM driver's name first, and one that names
    /// another driver than the card's kind is sent no request of that kind:
    /// a driver's requests share their numbers with every other driver's.
    #[test]
    fn a_node_is_sent_a_drivers_request_only_when_it_names_that_driver() {
        let virtio = Told::new("virtio_gpu", &[(1, 1), (2, 1)], None);
        assert_eq!(ask_node(Kind::VirtioGpu, &virtio).unwrap(), Offer { gl: true, vulkan: false });
        assert!(virtio.sent.borrow().iter().all(|r| r.starts_with("virtgpu ")), "{:?}", virtio.sent);
        let vmware = Told::new("vmwgfx", &[], Some(1));
        assert_eq!(ask_node(Kind::Vmware, &vmware).unwrap(), Offer { gl: true, vulkan: false });
        assert_eq!(*vmware.sent.borrow(), ["vmw 2"]);

        for (kind, named) in [(Kind::VirtioGpu, "i915"), (Kind::VirtioGpu, "vmwgfx"), (Kind::Vmware, "virtio_gpu"), (Kind::Vmware, "")] {
            let other = Told::new(named, &[(1, 1)], Some(1));
            let refused = ask_node(kind, &other).expect_err("another driver's node").to_string();
            assert!(refused.contains(kind.drm_name()), "{refused}");
            assert!(other.sent.borrow().is_empty(), "{named} was sent {:?}", other.sent);
        }
    }

    /// The first question's refusal is an error; a later parameter that the
    /// kernel does not answer counts as 0, as it does for Mesa.
    #[test]
    fn the_first_question_decides_whether_a_card_could_be_asked() {
        let silent = Told::new("virtio_gpu", &[], None);
        assert!(ask_node(Kind::VirtioGpu, &silent).is_err());
        assert_eq!(*silent.sent.borrow(), ["virtgpu 1"]);
        let old_kernel = Told::new("virtio_gpu", &[(1, 1)], None);
        assert_eq!(ask_node(Kind::VirtioGpu, &old_kernel).unwrap(), Offer { gl: true, vulkan: false }, "no contexts of a kind, no list: virgl by the feature");
        assert!(ask_node(Kind::Vmware, &Told::new("vmwgfx", &[], None)).is_err());
    }

    /// A node that is no DRM device refuses the request, and a path that is
    /// not there cannot be opened: both are errors, never an offer.
    #[test]
    fn a_node_that_cannot_answer_is_an_error() {
        let file = std::env::temp_dir().join(format!("embra-boot-virtual-gpu-{}", std::process::id()));
        std::fs::write(&file, b"").unwrap();
        for kind in [Kind::VirtioGpu, Kind::Vmware] {
            assert!(ask(kind, &file).is_err(), "a plain file refuses the request");
            assert!(ask(kind, &file.with_extension("absent")).is_err());
        }
        let _ = std::fs::remove_file(&file);
    }
}
