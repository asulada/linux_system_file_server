//! 节点存储：结构体数组（SoA），id 就是数组下标（u32）。
//! 替代 Go 侧的 `map[uint64]*FileNode`：1M 节点下 SoA 约 30MB，map 要 100MB+。

pub const NO_NODE: u32 = u32::MAX;

pub struct NodeStore {
    pub alive: Vec<bool>,
    pub name_off: Vec<u32>,
    pub name_len: Vec<u32>,
    pub parent: Vec<u32>,
    pub first_child: Vec<u32>,
    pub next_sibling: Vec<u32>,
    pub size: Vec<u64>,
    pub mtime: Vec<i64>,
    pub is_dir: Vec<bool>,
}

impl NodeStore {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            alive: Vec::with_capacity(n),
            name_off: Vec::with_capacity(n),
            name_len: Vec::with_capacity(n),
            parent: Vec::with_capacity(n),
            first_child: Vec::with_capacity(n),
            next_sibling: Vec::with_capacity(n),
            size: Vec::with_capacity(n),
            mtime: Vec::with_capacity(n),
            is_dir: Vec::with_capacity(n),
        }
    }

    pub fn len(&self) -> usize {
        self.alive.len()
    }

    pub fn is_empty(&self) -> bool {
        self.alive.is_empty()
    }

    /// 追加一个节点，返回其 id。父节点的 children 链表头插。
    #[allow(clippy::too_many_arguments)]
    pub fn push(
        &mut self,
        name_off: u32,
        name_len: u32,
        parent: u32,
        size: u64,
        mtime: i64,
        is_dir: bool,
    ) -> u32 {
        let id = self.alive.len() as u32;
        self.alive.push(true);
        self.name_off.push(name_off);
        self.name_len.push(name_len);
        self.parent.push(parent);
        self.first_child.push(NO_NODE);
        self.next_sibling.push(NO_NODE);
        self.size.push(size);
        self.mtime.push(mtime);
        self.is_dir.push(is_dir);
        if parent != NO_NODE {
            let old_first = self.first_child[parent as usize];
            self.first_child[parent as usize] = id;
            self.next_sibling[id as usize] = old_first;
        }
        id
    }

    /// 标记删除（不回收 id，与 Go 侧 `lastID` 单调递增一致）。
    pub fn remove(&mut self, id: u32) {
        if (id as usize) < self.alive.len() {
            self.alive[id as usize] = false;
        }
    }

    pub fn children(&self, id: u32) -> Children<'_> {
        if id == NO_NODE || id as usize >= self.alive.len() {
            return Children {
                store: self,
                next: NO_NODE,
            };
        }
        Children {
            store: self,
            next: self.first_child[id as usize],
        }
    }

    /// 子树 id 集合（含 root 自身）。走 children 链表一次 O(子树大小)。
    pub fn subtree(&self, root: u32, out: &mut Vec<u32>) {
        out.clear();
        if root == NO_NODE || root as usize >= self.alive.len() {
            return;
        }
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            out.push(id);
            let mut c = self.first_child[id as usize];
            while c != NO_NODE {
                stack.push(c);
                c = self.next_sibling[c as usize];
            }
        }
    }

    /// 节点自身占用的字节数（不含名字池）。
    pub fn bytes(&self) -> u64 {
        self.alive.capacity() as u64
            + 4 * self.name_off.capacity() as u64
            + 4 * self.name_len.capacity() as u64
            + 4 * self.parent.capacity() as u64
            + 4 * self.first_child.capacity() as u64
            + 4 * self.next_sibling.capacity() as u64
            + 8 * self.size.capacity() as u64
            + 8 * self.mtime.capacity() as u64
            + self.is_dir.capacity() as u64
    }
}

pub struct Children<'a> {
    store: &'a NodeStore,
    next: u32,
}

impl<'a> Iterator for Children<'a> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        if self.next == NO_NODE {
            return None;
        }
        let id = self.next;
        self.next = self.store.next_sibling[id as usize];
        Some(id)
    }
}
