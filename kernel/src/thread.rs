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
    /// Threads cùng process chia sẻ CR3; threads khác process có CR3 khác -> isolation.
    pub cr3: u64,
    /// Số lần còn lại được phép chạy (mỗi lần schedule_next chọn thread này thì giảm 1).
    /// Khi về 0, thread không được đẩy lại ready_queue sau SYS_YIELD -> giúp het thread de vao GUI.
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
            runs_left: 3, // mặc định chạy 3 lan roi ket thuc
        }
    }

    /// Tạo luồng với CR3 riêng (dùng khi tạo process mới có không gian địa chỉ độc lập)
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
        self
    }
}
