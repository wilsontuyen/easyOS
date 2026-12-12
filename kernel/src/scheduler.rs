use crate::context::CpuContext;
use crate::log::log_info;
use crate::serial_println;
use crate::thread::{Thread, ThreadId, ThreadState};
use spin::Mutex;

const MAX_THREADS: usize = 8;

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
        }
    }

    /// Thêm một thread mới vào scheduler, trả về thread_id
    pub fn add_thread(&mut self, mut thread: Thread) -> ThreadId {
        let id = self.next_id;
        self.next_id += 1;

        let slot = self
            .threads
            .iter()
            .position(|t| t.is_none())
            .expect("Easy OS: qua nhieu thread (toi da 8)");

        thread.id = id;
        self.threads[slot] = Some(thread);
        self.ready_push(id);
        serial_println!("[SCHED] Tao thread #{} '{}'", id, self.threads[slot].as_ref().unwrap().name);
        log_info("SCHED: tạo thread mới");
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
        // Danh dau thread hien tai (duoc goi tu SYS_YIELD hoac SYS_EXIT)
        // Dung index thay vì &mut reference de tranh double borrow voi self.ready_push().
        if let Some(cur_id) = self.current {
            let slot = self.threads.iter().position(|t| t.as_ref().map_or(false, |t| t.id == cur_id));
            if let Some(slot) = slot {
                let mut t = self.threads[slot].unwrap(); // Thread la Copy, borrow ket thúc ngay
                match t.state {
                    ThreadState::Running => {
                        // Thread yeu cau nhang CPU (SYS_YIELD): giam so lan chay con lai.
                        // Neu con lan chay, dua ve Ready queue; neu het, danh dau Terminated.
                        if t.runs_left > 0 {
                            t.runs_left -= 1;
                            if t.runs_left > 0 {
                                t.state = ThreadState::Ready;
                                self.threads[slot] = Some(t);
                                self.ready_push(cur_id);
                                serial_println!("[SCHED] Thread #{} chuyển sang Ready (con {} lần)", cur_id, t.runs_left);
                            } else {
                                t.state = ThreadState::Terminated;
                                self.threads[slot] = Some(t);
                                serial_println!("[SCHED] Thread #{} hết lượt chạy, kết thúc", cur_id);
                            }
                        } else {
                            t.state = ThreadState::Terminated;
                            self.threads[slot] = Some(t);
                            serial_println!("[SCHED] Thread #{} đã hết lượt, kết thúc", cur_id);
                        }
                    }
                    ThreadState::Terminated => {
                        serial_println!("[SCHED] Thread #{} đã kết thúc, bỏ qua", cur_id);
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

            // Lay con tro context truoc (borrow ket thúc trong block nay)
            let ctx_ptr = {
                if let Some(t) = self.thread_by_id_mut(next_id) {
                    if t.state == ThreadState::Ready {
                        &mut t.context as *mut CpuContext
                    } else {
                        core::ptr::null_mut()
                    }
                } else {
                    core::ptr::null_mut()
                }
            };

            if !ctx_ptr.is_null() {
                // Borrow tiep tuc de doi state
                if let Some(t) = self.thread_by_id_mut(next_id) {
                    t.state = ThreadState::Running;
                }
                self.current = Some(next_id);
                let new_cr3 = self.thread_by_id(next_id).map(|t| t.cr3).unwrap_or(0);
                self.current_cr3 = new_cr3;
                serial_println!(
                    "[SCHED] Chuyen den thread #{} '{}' (CR3=0x{:016X})",
                    next_id,
                    self.thread_by_id(next_id).map_or("<unknown>", |t| t.name),
                    new_cr3
                );
                log_info("SCHED: chuyen den thread tiep theo");
                return Some((ctx_ptr, new_cr3));
            }
            // Neu thread khong phai Ready (da terminated), bo qua va chon tiep
        }
    }

    pub fn current_id(&self) -> Option<ThreadId> {
        self.current
    }

    pub fn current_cr3(&self) -> u64 {
        self.current_cr3
    }

    pub fn mark_current_terminated(&mut self) {
        if let Some(cur_id) = self.current {
            if let Some(t) = self.thread_by_id_mut(cur_id) {
                t.state = ThreadState::Terminated;
                serial_println!("[SCHED] Thread #{} kết thúc (Terminated)", cur_id);
                log_info("SCHED: thread hiện tại kết thúc");
            }
        }
    }

    /// Dat thread hien tai (duoc goi truoc khi switch_to_user lan dau tu kernel_main)
    pub fn set_current(&mut self, id: ThreadId) {
        // Initial dispatch must remove this thread's existing ready entry.
        let queued = self.ready_count;
        for _ in 0..queued {
            if let Some(ready_id) = self.ready_pop() {
                if ready_id != id {
                    self.ready_push(ready_id);
                }
            }
        }
        self.current = Some(id);
        self.current_cr3 = self.thread_by_id(id).map_or(0, |t| t.cr3);
        if let Some(t) = self.thread_by_id_mut(id) {
            t.state = ThreadState::Running;
            serial_println!("[SCHED] Đặt thread hiện tại #{} '{}'", id, t.name);
        }
    }

    /// Danh dau thread hien tai da bi ngat timer preempt la Ready va dua vao ready queue.
    /// TIEU HAO 1 runs_left: neu het luot, danh dau Terminated (de ket thuc va cho GUI khoi dong).
    pub unsafe fn preempt_current(&mut self) {
        if let Some(cur_id) = self.current {
            let runs_left = {
                if let Some(t) = self.thread_by_id_mut(cur_id) {
                    if t.state == ThreadState::Running {
                        if t.runs_left > 0 {
                            t.runs_left -= 1;
                        }
                        t.runs_left
                    } else {
                        return;
                    }
                } else {
                    return;
                }
            };

            if runs_left == 0 {
                if let Some(t) = self.thread_by_id_mut(cur_id) {
                    t.state = ThreadState::Terminated;
                }
                serial_println!("[SCHED] Timer preempt thread #{} hết lượt, kết thúc", cur_id);
            } else {
                if let Some(t) = self.thread_by_id_mut(cur_id) {
                    t.state = ThreadState::Ready;
                }
                self.ready_push(cur_id);
                serial_println!(
                    "[SCHED] Timer preempt thread #{} -> Ready (con {} lần)",
                    cur_id, runs_left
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

pub fn mark_current_terminated() {
    SCHEDULER.lock().mark_current_terminated()
}

pub fn set_current(id: ThreadId) {
    SCHEDULER.lock().set_current(id);
}
