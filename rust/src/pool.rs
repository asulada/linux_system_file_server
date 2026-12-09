//! 字符串池：所有节点名存进一个大 `String`，节点只存 (offset, len)。
//! 对齐 Go 侧的 `NameBytes`（40MB @1M 节点）。

pub struct NamePool {
    data: String,
}

impl NamePool {
    pub fn new() -> Self {
        Self {
            data: String::with_capacity(1 << 20),
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            data: String::with_capacity(cap),
        }
    }

    /// 追加一个名字，返回 (offset, len)。同一个名字重复写入不做去重（与 Go 侧一致）。
    pub fn intern(&mut self, name: &str) -> (u32, u32) {
        let off = self.data.len() as u32;
        self.data.push_str(name);
        (off, name.len() as u32)
    }

    pub fn get(&self, off: u32, len: u32) -> &str {
        &self.data[off as usize..(off + len) as usize]
    }

    pub fn bytes(&self) -> u64 {
        self.data.capacity() as u64
    }
}

impl Default for NamePool {
    fn default() -> Self {
        Self::new()
    }
}
