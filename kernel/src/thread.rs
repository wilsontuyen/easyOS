use crate::context::CpuContext;

/// ID duy nhất của một luồng (thread)
pub type ThreadId = usize;

/// Trạng thái của luồng
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    /// Luồng sẵn sàng được lập lịch
    Ready,
    /// Luồng đang chạy trên CPU
    Running,
    /// Luồng đang chờ (không dùng trong Bước 2)
    Blocked,
    /// Luồng đã kết thúc
    Terminated,
}

/// Cấu trúc đại diện cho một luồng (thread) trong Easy OS
#[derive(Clone, Copy)]
pub struct Thread {
    pub id: ThreadId,
    pub name: &'static str,
    pub state: ThreadState,
    /// Ngữ cảnh CPU lưu/restore khi chuyển luồng (RIP, RSP, RFLAGS, CS, SS, ...)
    pub context: CpuContext,
    /// Điểm vào (entry point) của luồng trong user mode
    pub user_entry_point: u64,
    /// Đỉnh stack của user mode (Ring 3)
    pub user_stack_top: u64,
    /// Code segment selector của user mode (đã OR với RPL=3)
    pub user_cs: u64,
    /// Data segment selector của user mode (đã OR với RPL=3)
    pub user_ss: u64,
    /// Địa chỉ vật lý của PML4 (CR3) cho process chứa thread này.
    /// Threads có thể dùng CR3 khác nhau; cách ly còn phụ thuộc các mapping user.
    pub cr3: u64,
    /// Nếu != 0, địa chỉ vật lý của bảng `PML4` cô lập (`PML4[0]` riêng) sẽ được tự động
    /// thu hồi toàn bộ trang nhớ + bảng trang khi thread/process này kết thúc.
    pub isolated_pml4: u64,
    /// Chỉ số khe (slot `0..MAX_THREADS`) trong Scheduler — xác định Kernel Stack riêng của luồng.
    pub slot: usize,
    /// Native ABI capability mask của tiến trình chứa luồng này (bit: VFS=1, UI=2, NET=4;
    /// `easy.sys`/`easy.mem` luôn được phép trong sandbox, không qua bit này).
    /// Xét lại tại mỗi lần gọi cổng ABI (`bie_abi::abi_dispatch`) — Zero-Trust.
    pub cap_mask: u32,
    /// Nếu `true`, luồng chạy không giới hạn số tick timer/yield cho tới khi tự thoát hoặc gặp fault.
    pub unlimited_runs: bool,
    /// Budget demo: giảm một lần khi thread Running bị preempt hoặc SYS_YIELD (khi `!unlimited_runs`).
    /// Khi về 0, scheduler đánh dấu Terminated; đây chưa phải lifetime production.
    pub runs_left: u32,
}

impl Thread {
    /// Tạo một luồng mới trong trạng thái Ready
    pub fn new(
        id: ThreadId,
        name: &'static str,
        entry_point: u64,
        user_stack_top: u64,
        user_cs: u64,
        user_ss: u64,
    ) -> Self {
        let context = CpuContext::new_user(entry_point, user_stack_top, user_cs as u16, user_ss as u16);

        // Mặc định dùng CR3 của kernel (không isolation giữa các thread đầu tiên)
        let kernel_cr3 = crate::memory::active_kernel_cr3();

        Self {
            id,
            name,
            state: ThreadState::Ready,
            context,
            user_entry_point: entry_point,
            user_stack_top,
            user_cs,
            user_ss,
            cr3: kernel_cr3,
            isolated_pml4: 0,
            slot: 0,
            cap_mask: 0,
            unlimited_runs: false,
            runs_left: 3, // mặc định chạy 3 lan roi ket thuc
        }
    }

    /// Tạo luồng với CR3 được chỉ định; hàm này không tạo mapping user độc lập.
    pub fn with_cr3(
        id: ThreadId,
        name: &'static str,
        entry_point: u64,
        user_stack_top: u64,
        user_cs: u64,
        user_ss: u64,
        cr3: u64,
    ) -> Self {
        let mut t = Self::new(id, name, entry_point, user_stack_top, user_cs, user_ss);
        t.cr3 = cr3;
        t
    }

    /// Dat so lan chay con lai cho thread
    pub fn with_runs_left(mut self, runs: u32) -> Self {
        self.runs_left = runs;
        self.unlimited_runs = false;
        self
    }

    /// Gắn `cap_mask` Native ABI (Zero-Trust) của tiến trình chứa luồng này.
    pub fn with_cap_mask(mut self, mask: u32) -> Self {
        self.cap_mask = mask;
        self
    }

    /// Gắn bảng `PML4` cô lập thuộc sở hữu của tiến trình này để tự động giải phóng khi kết thúc.
    pub fn with_isolated_pml4(mut self, pml4_phys: u64) -> Self {
        self.cr3 = pml4_phys;
        self.isolated_pml4 = pml4_phys;
        self
    }

    /// Cho phép tiến trình chạy không giới hạn số tick timer cho tới khi gọi Exit hoặc gặp lỗi Ring 3.
    pub fn with_unlimited_runs(mut self) -> Self {
        self.unlimited_runs = true;
        self
    }
}
