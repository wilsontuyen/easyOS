"""P1 virtio-gpu: kernel chuyển sang card ảo virtio-gpu (1AF4:1050) khi QEMU chạy
`-vga std -device virtio-gpu-pci`; GUI render qua control queue và đổi độ phân giải
thật (TRANSFER_TO_HOST_2D + RESOURCE_FLUSH), theo docs/DISPLAY_DRIVERS_ROADMAP.md."""
import time
from gui_session import GuiSession
from qemu_image import build_image


def settings(s):
    s.right_click(s.width - 15, 60)
    for _ in range(3):
        s.key('down')
    s.key('ret')


def main():
    # extra_args thay thế media mặc định của GuiSession, nên phải tự truyền đĩa boot.
    image = build_image()
    with GuiSession('virtio_gpu_smoke', extra_args=[
            '-drive', f'format=raw,snapshot=on,file={image}',
            '-device', 'virtio-gpu-pci,id=virtio0']) as s:
        s.wait_log('[DISPLAY] adapter=virtio-gpu')
        log = s.log()
        assert 'adapter=virtio-gpu' in log
        assert 'native VBE/GOP' not in log.split('adapter=virtio-gpu')[0].split('[DISPLAY]')[-1]
        frame = s.shot('desktop_virtio', device='virtio0')
        assert frame.size == (s.width, s.height), frame.size
        # Đổi độ phân giải 800 x 600 qua hộp thoại Cài đặt màn hình (preset index 1).
        settings(s)
        for _ in range(7):
            s.key('up')
        s.key('down')
        s.key('ret')
        s.wait_log('[DISPLAY] applied 800 x 600')
        time.sleep(0.4)
        frame = s.shot('mode_800x600', device='virtio0')
        assert frame.size == (800, 600), frame.size
        s.healthy()
        print('PASS: virtio-gpu adapter active, desktop renders via control queue, 800x600 switch works')


if __name__ == '__main__':
    main()
