use crate::context::CpuContext;
use crate::serial_println;
use crate::thread::{Thread, ThreadId, ThreadState};
use spin::Mutex;

pub const MAX_THREADS: usize = 8;

pub struct Scheduler {
    threads: [Option<Thread>; MAX_THREADS],
    ready_queue: [ThreadId; MAX_THREADS],
    ready_head: usize,
    ready_tail: usize,
    ready_count: usize,
    current: Option<ThreadId>,
    next_id: ThreadId,
    /// CR3 (địa chỉ PML4) của thread đang chạy hiện tại. Dùng để biết khi nào cần reload CR3.
    current_cr3: u64,
    /// Danh sách địa chỉ vật lý các `PML4` cô lập của tiến trình vừa kết thúc, chờ thu hồi frame.
    reaped_pml4s: [u64; MAX_THREADS],
    reaped_count: usize,
}

impl Scheduler {
    pub const fn new() -> Self {
        Scheduler {
            threads: [None; MAX_THREADS],
            ready_queue: [0; MAX_THREADS],
            ready_head: 0,
            ready_tail: 0,
            ready_count: 0,
            current: None,
            next_id: 0,
            current_cr3: 0,
            reaped_pml4s: [0; MAX_THREADS],
            reaped_count: 0,
        }
    }

    #[inline]
    fn queue_reaped_pml4(&mut self, pml4_phys: u64) {
        if pml4_phys != 0 && self.reaped_count < MAX_THREADS {
            self.reaped_pml4s[self.reaped_count] = pml4_phys;
            self.reaped_count += 1;
        }
    }

    /// Rút toàn bộ danh sách `PML4` cô lập cần giải phóng khỏi hàng đợi chờ thu hồi.
    pub fn drain_reaped_pml4s(&mut self, out: &mut [u64; MAX_THREADS]) -> usize {
        let count = self.reaped_count;
        for i in 0..count {
            out[i] = self.reaped_pml4s[i];
            self.reaped_pml4s[i] = 0;
        }
        self.reaped_count = 0;
        count
    }

    /// Thêm một thread mới vào scheduler, trả về thread_id
    pub fn add_thread(&mut self, mut thread: Thread) -> ThreadId {
        // Dọn các slot đã Terminated còn sót lại (nếu có) trước khi tìm slot trống.
        for slot in 0..MAX_THREADS {
            if let Some(t) = self.threads[slot] {
                if t.state == ThreadState::Terminated && self.current != Some(t.id) {
                    self.queue_reaped_pml4(t.isolated_pml4);
                    self.threads[slot] = None;
                }
            }
        }

        let id = self.next_id;
        self.next_id += 1;

        let slot = self
            .threads
            .iter()
            .position(|t| t.is_none())
            .expect("Easy OS: qua nhieu thread (toi da 8)");

        thread.id = id;
        thread.slot = slot;
        self.threads[slot] = Some(thread);
        self.ready_push(id);
        serial_println!(
            "[SCHED] Tao thread #{} '{}' (slot={})",
            id,
            self.threads[slot].as_ref().unwrap().name,
            slot
        );
        crate::log_info!("SCHED: tạo thread mới");
        id
    }

    /// Lấy tham chiếu đến thread theo id (không borrow mutable)
    pub fn thread_by_id(&self, id: ThreadId) -> Option<&Thread> {
        self.threads
            .iter()
            .find_map(|t| t.as_ref().filter(|t| t.id == id))
    }

    /// Lấy mutable reference đến thread theo id
    pub fn thread_by_id_mut(&mut self, id: ThreadId) -> Option<&mut Thread> {
        self.threads
            .iter_mut()
            .find_map(|t| t.as_mut().filter(|t| t.id == id))
    }

    fn ready_push(&mut self, id: ThreadId) {
        if self.ready_count < MAX_THREADS {
            self.ready_queue[self.ready_tail] = id;
            self.ready_tail = (self.ready_tail + 1) % MAX_THREADS;
            self.ready_count += 1;
        }
    }

    fn ready_pop(&mut self) -> Option<ThreadId> {
        if self.ready_count > 0 {
            let id = self.ready_queue[self.ready_head];
            self.ready_head = (self.ready_head + 1) % MAX_THREADS;
            self.ready_count -= 1;
            Some(id)
        } else {
            None
        }
    }

    /// Chọn thread tiếp theo từ ready queue.
    /// Tra ve tuple (con tro den CpuContext, CR3 cua thread moi).
    /// Con tro chi hop ly khi Scheduler chua duoc thay doi (dung ngay trong cung lan goi).
    pub unsafe fn schedule_next(&mut self) -> Option<(*mut CpuContext, u64)> {
        if let Some(cur_id) = self.current {
            let slot = self
                .threads
                .iter()
                .position(|t| t.as_ref().map_or(false, |t| t.id == cur_id));
            if let Some(slot) = slot {
                let mut t = self.threads[slot].unwrap();
                match t.state {
                    ThreadState::Running => {
                        if t.unlimited_runs {
                            t.state = ThreadState::Ready;
                            self.threads[slot] = Some(t);
                            self.ready_push(cur_id);
                        } else if t.runs_left > 0 {
                            t.runs_left -= 1;
                            if t.runs_left > 0 {
                                t.state = ThreadState::Ready;
                                self.threads[slot] = Some(t);
                                self.ready_push(cur_id);
                                serial_println!(
                                    "[SCHED] Thread #{} chuyển sang Ready (con {} lần)",
                                    cur_id,
                                    t.runs_left
                                );
                            } else {
                                self.queue_reaped_pml4(t.isolated_pml4);
                                self.threads[slot] = None;
                                serial_println!("[SCHED] Thread #{} hết lượt chạy, kết thúc", cur_id);
                            }
                        } else {
                            self.queue_reaped_pml4(t.isolated_pml4);
                            self.threads[slot] = None;
                            serial_println!("[SCHED] Thread #{} đã hết lượt, kết thúc", cur_id);
                        }
                    }
                    ThreadState::Terminated => {
                        self.queue_reaped_pml4(t.isolated_pml4);
                        self.threads[slot] = None;
                        serial_println!("[SCHED] Thread #{} đã kết thúc, giải phóng slot {}", cur_id, slot);
                    }
                    _ => {}
                }
            }
        }

        // Chon thread tiep theo tu ready queue
        loop {
            if self.ready_count == 0 {
                self.current = None;
                serial_println!("[SCHED] Không còn thread sẵn sàng");
                return None;
            }
            let next_id = self.ready_pop().unwrap();

            let picked = {
                if let Some(t) = self.thread_by_id_mut(next_id) {
                    if t.state == ThreadState::Ready {
                        t.state = ThreadState::Running;
                        Some((&mut t.context as *mut CpuContext, t.cr3, t.slot, t.name))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some((ctx_ptr, new_cr3, next_slot, name)) = picked {
                self.current = Some(next_id);
                self.current_cr3 = new_cr3;
                crate::syscall::activate_thread_kernel_stack(next_slot);
                serial_println!(
                    "[SCHED] Chuyen den thread #{} '{}' (slot={}, CR3=0x{:016X})",
                    next_id,
                    name,
                    next_slot,
                    new_cr3
                );
                crate::log_info!("SCHED: chuyển đến thread tiếp theo");
                return Some((ctx_ptr, new_cr3));
            }
        }
    }

    /// Chọn luồng `Ready` đầu tiên để bắt đầu chạy từ trạng thái idle (`current == None`).
    pub fn start_first_ready(&mut self) -> Option<(*const CpuContext, u64)> {
        while let Some(first_id) = self.ready_pop() {
            let picked = if let Some(t) = self.thread_by_id_mut(first_id) {
                if t.state == ThreadState::Ready {
                    t.state = ThreadState::Running;
                    Some((&t.context as *const CpuContext, t.cr3, t.slot, t.name))
                } else {
                    None
                }
            } else {
                None
            };

            if let Some((ctx_ptr, cr3, slot, name)) = picked {
                self.current = Some(first_id);
                self.current_cr3 = cr3;
                crate::syscall::activate_thread_kernel_stack(slot);
                serial_println!(
                    "[SCHED] Bắt đầu thread đầu tiên #{} '{}' (slot={}, CR3=0x{:016X})",
                    first_id,
                    name,
                    slot,
                    cr3
                );
                return Some((ctx_ptr, cr3));
            }
        }
        None
    }

    pub fn current_id(&self) -> Option<ThreadId> {
        self.current
    }

    pub fn current_cr3(&self) -> u64 {
        self.current_cr3
    }

    /// Đánh dấu thread hiện tại kết thúc, giải phóng ngay slot và đưa `isolated_pml4` vào danh sách thu hồi.
    pub fn mark_current_terminated(&mut self) -> Option<ThreadId> {
        if let Some(cur_id) = self.current {
            if let Some(slot) = self
                .threads
                .iter()
                .position(|t| t.as_ref().map_or(false, |t| t.id == cur_id))
            {
                if let Some(t) = self.threads[slot].take() {
                    self.queue_reaped_pml4(t.isolated_pml4);
                    serial_println!(
                        "[SCHED] Thread #{} '{}' kết thúc (Terminated, giải phóng slot {})",
                        cur_id,
                        t.name,
                        slot
                    );
                    crate::log_info!("SCHED: thread hiện tại kết thúc");
                }
            }
            self.current = None;
            return Some(cur_id);
        }
        None
    }

    /// Dat thread hien tai (duoc goi truoc khi switch_to_user lan dau tu kernel_main / context_self_test)
    pub fn set_current(&mut self, id: ThreadId) {
        let queued = self.ready_count;
        for _ in 0..queued {
            if let Some(ready_id) = self.ready_pop() {
                if ready_id != id {
                    self.ready_push(ready_id);
                }
            }
        }
        self.current = Some(id);
        let (cr3, slot_opt) = self
            .thread_by_id(id)
            .map_or((0, None), |t| (t.cr3, Some(t.slot)));
        self.current_cr3 = cr3;
        if let Some(slot) = slot_opt {
            crate::syscall::activate_thread_kernel_stack(slot);
        }
        if let Some(t) = self.thread_by_id_mut(id) {
            t.state = ThreadState::Running;
            serial_println!("[SCHED] Đặt thread hiện tại #{} '{}'", id, t.name);
        }
    }

    /// Danh dau thread hien tai da bi ngat timer preempt la Ready va dua vao ready queue.
    /// Khi `!unlimited_runs`, tiêu hao 1 `runs_left`: nếu hết lượt thì giải phóng slot & thu hồi PML4.
    pub unsafe fn preempt_current(&mut self) {
        if let Some(cur_id) = self.current {
            let slot = match self
                .threads
                .iter()
                .position(|t| t.as_ref().map_or(false, |t| t.id == cur_id))
            {
                Some(s) => s,
                None => return,
            };

            let mut t = match self.threads[slot] {
                Some(thread) if thread.state == ThreadState::Running => thread,
                _ => return,
            };

            if t.unlimited_runs {
                t.state = ThreadState::Ready;
                self.threads[slot] = Some(t);
                self.ready_push(cur_id);
                return;
            }

            if t.runs_left > 0 {
                t.runs_left -= 1;
            }

            if t.runs_left == 0 {
                self.queue_reaped_pml4(t.isolated_pml4);
                self.threads[slot] = None;
                self.current = None;
                serial_println!("[SCHED] Timer preempt thread #{} hết lượt, kết thúc", cur_id);
            } else {
                t.state = ThreadState::Ready;
                self.threads[slot] = Some(t);
                self.ready_push(cur_id);
                serial_println!(
                    "[SCHED] Timer preempt thread #{} -> Ready (con {} lần)",
                    cur_id,
                    t.runs_left
                );
            }
        }
    }
}

pub static SCHEDULER: Mutex<Scheduler> = Mutex::new(Scheduler::new());

// --- Wrapper an toàn (không unsafe) ---

pub fn add_thread(thread: Thread) -> ThreadId {
    SCHEDULER.lock().add_thread(thread)
}

pub unsafe fn schedule_next() -> Option<(*mut CpuContext, u64)> {
    SCHEDULER.lock().schedule_next()
}

pub fn current_id() -> Option<ThreadId> {
    SCHEDULER.lock().current
}

pub fn current_cr3() -> u64 {
    SCHEDULER.lock().current_cr3
}

pub fn mark_current_terminated() -> Option<ThreadId> {
    SCHEDULER.lock().mark_current_terminated()
}

pub fn set_current(id: ThreadId) {
    SCHEDULER.lock().set_current(id);
}
