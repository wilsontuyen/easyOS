---
name: present-scaling-fix
description: Integer nearest-neighbor scaling in canvas present_full/present_rect so a smaller logic viewport fills the physical screen on real VBE/GOP hardware.
metadata:
  type: project
---

On real hardware (no Bochs/VirtIO modeset), `set_mode` shrinks `canvas.info` to a logic viewport inside the unchanged native physical framebuffer, but `present_full`/`present_rect` copied the back buffer 1:1 to the top-left of physical VRAM — desktop painted only a small top-left rectangle, rest stayed gray.

Fix: track `phys_w`/`phys_h`/`phys_stride` separately from logic `canvas.info` in `GuiCanvas` (kernel/src/canvas.rs), captured at construction from the boot framebuffer. Add integer nearest-neighbor (fixed-point) scaling in `present_full` and `present_rect` when `logic != phys`, flushing physical coordinates. Mouse/dirty-rects stay in logic space (clamped to `canvas.info`), so scaling maps them to physical coords correctly. VMware (`set_mode_vmware` in kernel/src/display.rs) and virtio-gpu (`set_mode` in kernel/src/virtio_gpu.rs) reprogram the output resolution, so they sync `phys == logic` and keep the fast 1:1 path.
