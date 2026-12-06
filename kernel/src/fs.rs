pub const MAX_NODES: usize = 64;
pub const MAX_NAME_LEN: usize = 24;
pub const MAX_FILE_SIZE: usize = 512;

#[derive(Clone, Copy)]
pub struct FsNode {
    pub used: bool,
    pub is_dir: bool,
    pub name: [u8; MAX_NAME_LEN],
    pub name_len: usize,
    pub parent: usize,
    pub content: [u8; MAX_FILE_SIZE],
    pub content_len: usize,
    pub generation: u64,
}

impl FsNode {
    pub const fn empty() -> Self {
        Self {
            used: false,
            is_dir: true,
            name: [0; MAX_NAME_LEN],
            name_len: 0,
            parent: 0,
            content: [0; MAX_FILE_SIZE],
            content_len: 0,
            generation: 0,
        }
    }

    pub fn set_name(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let len = bytes.len().min(MAX_NAME_LEN);
        self.name = [0; MAX_NAME_LEN];
        self.name[..len].copy_from_slice(&bytes[..len]);
        self.name_len = len;
    }

    pub fn get_name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("???")
    }

    pub fn set_content(&mut self, data: &[u8]) {
        let len = data.len().min(MAX_FILE_SIZE);
        self.content = [0; MAX_FILE_SIZE];
        self.content[..len].copy_from_slice(&data[..len]);
        self.content_len = len;
    }

    #[allow(dead_code)]
    pub fn get_content_str(&self) -> &str {
        core::str::from_utf8(&self.content[..self.content_len]).unwrap_or("")
    }
}

pub struct RamFileSystem {
    pub nodes: [FsNode; MAX_NODES],
}

impl RamFileSystem {
    pub fn new() -> Self {
        let mut fs = Self {
            nodes: [FsNode::empty(); MAX_NODES],
        };
        fs.nodes[0].used = true;
        fs.nodes[0].is_dir = true;
        fs.nodes[0].set_name("Root");
        fs.nodes[0].parent = 0;

        let sys_id = fs.create_folder(0, "System").unwrap_or(0);
        fs.create_folder(sys_id, "Drivers");
        fs.create_folder(sys_id, "Boot");

        let doc_id = fs.create_folder(0, "Documents").unwrap_or(0);
        fs.create_file(
            doc_id,
            "readme.txt",
            b"Chao mung den voi MyRustOS!\nDay la trinh soan thao Easy Notepad.\nGo van ban va nhan Ctrl+S de luu lai.\nChuc ban co trai nghiem tuyet voi!",
        );
        fs.create_file(
            doc_id,
            "todo.txt",
            b"- Nang cap GUI va Dirty-Rect\n- Them Easy Notepad\n- Ho tro phim tat Ctrl+S\n- Thu nghiem he thong file RAM",
        );

        fs.create_folder(0, "Projects");
        fs.create_folder(0, "Games");

        fs.create_file(
            0,
            "welcome.txt",
            b"He dieu hanh MyRustOS (Rust Nightly no_std).\nNhan phim 'F' hoac click '+ File [F]' de tao file moi.\nNhan Enter de mo file vao Notepad!",
        );

        fs
    }

    pub fn create_folder(&mut self, parent: usize, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        for i in 1..MAX_NODES {
            if !self.nodes[i].used {
                self.nodes[i].generation = self.nodes[i].generation.wrapping_add(1);
                self.nodes[i].used = true;
                self.nodes[i].is_dir = true;
                self.nodes[i].parent = parent;
                self.nodes[i].set_name(name);
                self.nodes[i].content_len = 0;
                return Some(i);
            }
        }
        None
    }

    pub fn create_file(&mut self, parent: usize, name: &str, content: &[u8]) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        for i in 1..MAX_NODES {
            if !self.nodes[i].used {
                self.nodes[i].generation = self.nodes[i].generation.wrapping_add(1);
                self.nodes[i].used = true;
                self.nodes[i].is_dir = false;
                self.nodes[i].parent = parent;
                self.nodes[i].set_name(name);
                self.nodes[i].set_content(content);
                return Some(i);
            }
        }
        None
    }

    pub fn delete_node(&mut self, target_idx: usize) {
        if target_idx == 0 {
            return;
        }
        if self.nodes[target_idx].is_dir {
            for i in 1..MAX_NODES {
                if self.nodes[i].used && self.nodes[i].parent == target_idx {
                    self.delete_node(i);
                }
            }
        }
        self.nodes[target_idx].used = false;
    }

    #[allow(dead_code)]
    pub fn delete_folder(&mut self, target_idx: usize) {
        self.delete_node(target_idx);
    }
}
