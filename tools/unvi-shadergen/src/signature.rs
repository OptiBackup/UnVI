//! Input and output signatures (`ISG1`/`OSG1`) of a captured shader container.

pub struct Element {
    pub name: String,
    pub index: u32,
    /// 0 none, else a system value (1 position, 6 vertex id, 8 instance id, 64 target...).
    pub system: u32,
    /// 1 uint, 2 int, 3 float.
    pub component: u32,
    pub register: u32,
    pub mask: u8,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// The part's data by its four-character code.
pub fn part<'a>(container: &'a [u8], fourcc: &[u8; 4]) -> Option<&'a [u8]> {
    let parts = u32_at(container, 28) as usize;
    (0..parts).find_map(|i| {
        let at = u32_at(container, 32 + 4 * i) as usize;
        let size = u32_at(container, at + 4) as usize;
        (&container[at..at + 4] == fourcc).then(|| &container[at + 8..at + 8 + size])
    })
}

pub fn elements(container: &[u8], fourcc: &[u8; 4]) -> Vec<Element> {
    let Some(data) = part(container, fourcc) else {
        return Vec::new();
    };
    (0..u32_at(data, 0) as usize)
        .map(|i| {
            let e = 8 + 32 * i;
            let name_at = u32_at(data, e + 4) as usize;
            let end = data[name_at..].iter().position(|&b| b == 0).unwrap() + name_at;
            Element {
                name: String::from_utf8_lossy(&data[name_at..end]).into_owned(),
                index: u32_at(data, e + 8),
                system: u32_at(data, e + 12),
                component: u32_at(data, e + 16),
                register: u32_at(data, e + 20),
                mask: data[e + 24],
            }
        })
        .collect()
}

impl Element {
    /// HLSL type of `n` components.
    pub fn hlsl_type(&self, n: u32) -> String {
        let base = match self.component {
            1 => "uint",
            2 => "int",
            _ => "float",
        };
        if n == 1 {
            base.into()
        } else {
            format!("{base}{n}")
        }
    }

    pub fn semantic(&self) -> String {
        match self.system {
            1 => "SV_Position".into(),
            6 => "SV_VertexID".into(),
            8 => "SV_InstanceID".into(),
            9 => "SV_IsFrontFace".into(),
            64 => format!("SV_Target{}", self.index),
            65 => "SV_Depth".into(),
            _ => format!("{}{}", self.name, self.index),
        }
    }

    /// Highest used channel + 1 (render targets are written from x).
    pub fn width(&self) -> u32 {
        8 - self.mask.leading_zeros()
    }

    /// Channels the element occupies in its register, from `first()`.
    pub fn count(&self) -> u32 {
        self.mask.count_ones()
    }

    pub fn first(&self) -> u32 {
        self.mask.trailing_zeros()
    }

    /// Its channels within the register, e.g. `zw`.
    pub fn swizzle(&self) -> &'static str {
        let first = self.first() as usize;
        &"xyzw"[first..first + self.count() as usize]
    }

    /// Struct member name: unique per semantic.
    pub fn member(&self, prefix: &str) -> String {
        format!("{prefix}_{}{}", self.name, self.index)
    }

    /// Register channel `channel` of this element, read through `owner`.
    pub fn channel(&self, owner: &str, prefix: &str, channel: u32) -> String {
        let member = format!("{owner}{}", self.member(prefix));
        if self.count() == 1 {
            member
        } else {
            let at = (channel - self.first()) as usize;
            format!("{member}.{}", &"xyzw"[at..=at])
        }
    }
}
