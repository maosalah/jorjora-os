//! Flattened device tree (DTB) reader: the whole node/property tree,
//! heap-free, so `arm64::platform` can use it before the memory manager is
//! up.
//!
//! - Walking: [`Fdt::root`], [`Fdt::children`], [`Fdt::props`],
//!   [`Fdt::parent`], [`Fdt::nodes`] (every node, document order),
//!   [`Fdt::find_path`] (`/chosen`, `/cpus`; unit addresses optional) and
//!   [`Fdt::resolve`] (paths or `/aliases` names).
//! - Addressing: the parent's `#address-cells`/`#size-cells` for
//!   [`Fdt::reg`], and every ancestor bus's `ranges` for [`Fdt::translate`]
//!   (empty `ranges` = identity, missing = not memory-mapped).
//! - Interrupts: `interrupt-parent` (inherited), the controller's
//!   `#interrupt-cells` ([`Fdt::interrupt`]), phandles ([`Fdt::by_phandle`])
//!   and `interrupt-map` rows (PCI INTx, [`Fdt::interrupt_map`]).
//! - `compatible` string lists: [`Fdt::is_compatible`],
//!   [`Fdt::find_compatible`].
//! - The header's `/memreserve/` block: [`Fdt::mem_reserve`].
//!
//! QEMU `virt` puts the DTB at the bottom of RAM for non-Linux images; the
//! MikroOS UEFI loader hands over a copy (`kernel::handoff`).

const MAGIC: u32 = 0xd00d_feed;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const NOP: u32 = 4;
const END: u32 = 9;

/// Deepest nesting [`Fdt::parent`] tracks (QEMU's tree is 5 deep).
const MAX_DEPTH: usize = 16;

pub fn be32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

fn align4(v: usize) -> usize {
    (v + 3) & !3
}

/// `n` big-endian cells starting at cell `i` as one number (wider than two
/// cells keeps the low 64 bits).
pub fn cells(val: &[u8], i: usize, n: usize) -> Option<u64> {
    (0..n).try_fold(0u64, |acc, k| Some((acc << 32) | be32(val, (i + k) * 4)? as u64))
}

#[derive(Clone, Copy)]
pub struct Fdt {
    blob: &'static [u8],
    structs: usize,
    structs_end: usize,
    strings: usize,
    rsvmap: usize,
}

/// A node: the offset of its BEGIN_NODE token in the blob.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Node(usize);

#[derive(Clone, Copy)]
pub struct Prop {
    pub name: &'static [u8],
    pub value: &'static [u8],
}

impl Prop {
    pub fn u32(&self) -> Option<u32> {
        be32(self.value, 0)
    }

    /// The value as a string (the first one of a list).
    pub fn str(&self) -> &'static str {
        let v = self.value;
        let n = v.iter().position(|&c| c == 0).unwrap_or(v.len());
        core::str::from_utf8(&v[..n]).unwrap_or("")
    }

    /// The strings of a string-list property (`compatible`).
    pub fn strings(&self) -> impl Iterator<Item = &'static [u8]> {
        self.value.split(|&c| c == 0).filter(|s| !s.is_empty())
    }
}

/// One `interrupt-map` row: the child unit address + specifier (as written,
/// compare after applying `interrupt-map-mask`), the parent controller's
/// phandle and the specifier in its format.
#[derive(Clone, Copy, Default)]
pub struct MapEntry {
    pub child: [u32; 4],
    pub child_cells: usize,
    pub parent: u32,
    pub spec: [u32; 4],
    pub spec_cells: usize,
}

impl Fdt {
    /// # Safety
    /// `va` must be mapped and, if the magic matches, hold a whole DTB.
    pub unsafe fn at(va: usize) -> Option<Fdt> {
        let hdr = unsafe { core::slice::from_raw_parts(va as *const u8, 40) };
        if be32(hdr, 0)? != MAGIC {
            return None;
        }
        let total = be32(hdr, 4)? as usize;
        if !(40..=(16 << 20)).contains(&total) {
            return None;
        }
        let blob = unsafe { core::slice::from_raw_parts(va as *const u8, total) };
        let structs = be32(blob, 8)? as usize;
        let strings = be32(blob, 12)? as usize;
        let rsvmap = be32(blob, 16)? as usize;
        let version = be32(blob, 20)?;
        // v17 headers carry the struct-block size; older ones run to END.
        let structs_end = if version >= 17 { structs + be32(blob, 36)? as usize } else { total };
        if structs >= total || strings >= total || structs_end > total {
            return None;
        }
        Some(Fdt { blob, structs, structs_end, strings, rsvmap })
    }

    pub fn size(&self) -> usize {
        self.blob.len()
    }

    fn tok(&self, p: usize) -> Option<u32> {
        if p + 4 > self.structs_end {
            return None;
        }
        be32(self.blob, p)
    }

    fn string(&self, off: usize) -> &'static [u8] {
        let s = self.blob.get(self.strings + off..).unwrap_or(&[]);
        &s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())]
    }

    /// Offset just past BEGIN_NODE + name of the node at `n`.
    fn body(&self, n: Node) -> Option<usize> {
        let rest = self.blob.get(n.0 + 4..self.structs_end)?;
        let len = rest.iter().position(|&c| c == 0)?;
        Some(align4(n.0 + 4 + len + 1))
    }

    /// The token at `p` and the offset after it.
    fn next(&self, p: usize) -> Option<(u32, usize)> {
        let t = self.tok(p)?;
        let q = match t {
            BEGIN_NODE => self.body(Node(p))?,
            PROP => align4(p + 12 + be32(self.blob, p + 4)? as usize),
            END_NODE | NOP => p + 4,
            END => p,
            _ => return None,
        };
        Some((t, q))
    }

    /// Offset just past the END_NODE of the node at `n`.
    fn end_of(&self, n: Node) -> Option<usize> {
        let mut p = self.body(n)?;
        let mut depth = 1usize;
        loop {
            let (t, q) = self.next(p)?;
            match t {
                BEGIN_NODE => depth += 1,
                END_NODE => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(q);
                    }
                }
                END => return None,
                _ => {}
            }
            p = q;
        }
    }

    pub fn root(&self) -> Node {
        let mut p = self.structs;
        while self.tok(p) == Some(NOP) {
            p += 4;
        }
        Node(p)
    }

    /// Node name including any `@unit-address`.
    pub fn name(&self, n: Node) -> &'static [u8] {
        let rest = self.blob.get(n.0 + 4..self.structs_end).unwrap_or(&[]);
        &rest[..rest.iter().position(|&c| c == 0).unwrap_or(0)]
    }

    /// The node's own properties.
    pub fn props(&self, n: Node) -> impl Iterator<Item = Prop> + '_ {
        let mut p = self.body(n);
        core::iter::from_fn(move || loop {
            let at = p?;
            let (t, q) = self.next(at)?;
            match t {
                NOP => p = Some(q),
                PROP => {
                    p = Some(q);
                    let len = be32(self.blob, at + 4)? as usize;
                    let name = self.string(be32(self.blob, at + 8)? as usize);
                    let value = self.blob.get(at + 12..at + 12 + len)?;
                    return Some(Prop { name, value });
                }
                _ => {
                    p = None;
                    return None;
                }
            }
        })
    }

    pub fn prop(&self, n: Node, name: &str) -> Option<Prop> {
        self.props(n).find(|p| p.name == name.as_bytes())
    }

    pub fn prop_u32(&self, n: Node, name: &str) -> Option<u32> {
        self.prop(n, name)?.u32()
    }

    /// Direct children.
    pub fn children(&self, n: Node) -> impl Iterator<Item = Node> + '_ {
        let mut p = self.body(n);
        core::iter::from_fn(move || loop {
            let at = p?;
            let (t, q) = self.next(at)?;
            match t {
                NOP | PROP => p = Some(q),
                BEGIN_NODE => {
                    p = self.end_of(Node(at));
                    return Some(Node(at));
                }
                _ => {
                    p = None;
                    return None;
                }
            }
        })
    }

    /// Every node in document order (root first).
    pub fn nodes(&self) -> impl Iterator<Item = Node> + '_ {
        let mut p = Some(self.root().0);
        core::iter::from_fn(move || loop {
            let at = p?;
            let (t, q) = self.next(at)?;
            match t {
                BEGIN_NODE => {
                    p = Some(q);
                    return Some(Node(at));
                }
                END => {
                    p = None;
                    return None;
                }
                _ => p = Some(q),
            }
        })
    }

    /// The parent node (`None` for the root).
    pub fn parent(&self, n: Node) -> Option<Node> {
        let mut stack = [0usize; MAX_DEPTH];
        let mut depth = 0usize;
        let mut p = self.root().0;
        loop {
            let (t, q) = self.next(p)?;
            match t {
                BEGIN_NODE => {
                    if p == n.0 {
                        return if depth == 0 { None } else { Some(Node(stack[depth - 1])) };
                    }
                    if depth == MAX_DEPTH {
                        return None;
                    }
                    stack[depth] = p;
                    depth += 1;
                }
                END_NODE => depth = depth.checked_sub(1)?,
                END => return None,
                _ => {}
            }
            p = q;
        }
    }

    /// Look a node up by absolute path (`/`, `/chosen`, `/cpus/cpu@0`). A
    /// component without `@` also matches a node of that base name.
    pub fn find_path(&self, path: &str) -> Option<Node> {
        let mut n = self.root();
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let want = comp.as_bytes();
            n = self.children(n).find(|&c| {
                let name = self.name(c);
                name == want || (!want.contains(&b'@') && name.split(|&b| b == b'@').next() == Some(want))
            })?;
        }
        Some(n)
    }

    /// Resolve an absolute path or an `/aliases` name (`serial0`). Anything
    /// after a `:` (stdout-path options such as `:115200n8`) is ignored.
    pub fn resolve(&self, path_or_alias: &str) -> Option<Node> {
        let p = path_or_alias.split(':').next().unwrap_or("");
        if p.starts_with('/') {
            return self.find_path(p);
        }
        let aliases = self.find_path("/aliases")?;
        let target = self.prop(aliases, p)?.str();
        self.find_path(target)
    }

    pub fn by_phandle(&self, ph: u32) -> Option<Node> {
        if ph == 0 {
            return None;
        }
        self.nodes()
            .find(|&n| self.prop_u32(n, "phandle").or_else(|| self.prop_u32(n, "linux,phandle")) == Some(ph))
    }

    pub fn is_compatible(&self, n: Node, compat: &str) -> bool {
        self.prop(n, "compatible").map_or(false, |p| p.strings().any(|s| s == compat.as_bytes()))
    }

    /// `status` is absent, "okay" or "ok".
    pub fn enabled(&self, n: Node) -> bool {
        self.prop(n, "status").map_or(true, |p| matches!(p.str(), "okay" | "ok"))
    }

    /// Every enabled node compatible with any of `compats`.
    pub fn all_compatible<'a>(&'a self, compats: &'a [&'a str]) -> impl Iterator<Item = Node> + 'a {
        self.nodes().filter(move |&n| compats.iter().any(|c| self.is_compatible(n, c)) && self.enabled(n))
    }

    /// The first enabled node compatible with any of `compats`.
    pub fn find_compatible(&self, compats: &[&str]) -> Option<Node> {
        self.all_compatible(compats).next()
    }

    /// `#address-cells` / `#size-cells` that `n` declares for its children
    /// (the spec's defaults: 2 and 1).
    pub fn child_cells(&self, n: Node) -> (usize, usize) {
        (
            self.prop_u32(n, "#address-cells").unwrap_or(2) as usize,
            self.prop_u32(n, "#size-cells").unwrap_or(1) as usize,
        )
    }

    /// The node's `reg` entries as (address, size) in its parent's address
    /// space (untranslated).
    pub fn reg(&self, n: Node) -> impl Iterator<Item = (u64, u64)> + '_ {
        let (ac, sc) = self.parent(n).map_or((2, 1), |p| self.child_cells(p));
        let val = self.prop(n, "reg").map_or(&[][..], |p| p.value);
        let stride = ac + sc;
        let count = if stride == 0 { 0 } else { val.len() / (stride * 4) };
        (0..count).filter_map(move |i| Some((cells(val, i * stride, ac)?, cells(val, i * stride + ac, sc)?)))
    }

    /// Translate `addr` — an address in the space bus `n` gives its children
    /// — up through every ancestor's `ranges` to a CPU physical address.
    /// `None` if a bus on the way has no `ranges` or no range covers it.
    pub fn translate(&self, n: Node, mut addr: u64) -> Option<u64> {
        let mut bus = n;
        while let Some(parent) = self.parent(bus) {
            let ranges = self.prop(bus, "ranges")?;
            if !ranges.value.is_empty() {
                let (cac, csc) = self.child_cells(bus);
                let (pac, _) = self.child_cells(parent);
                let stride = cac + pac + csc;
                let mut hit = None;
                for i in 0..ranges.value.len() / (stride * 4) {
                    let c = cells(ranges.value, i * stride, cac)?;
                    let p = cells(ranges.value, i * stride + cac, pac)?;
                    let s = cells(ranges.value, i * stride + cac + pac, csc)?;
                    if addr >= c && addr - c < s {
                        hit = Some(p + (addr - c));
                        break;
                    }
                }
                addr = hit?;
            }
            bus = parent;
        }
        Some(addr)
    }

    /// `reg` entry `i` of `n` as a CPU physical (base, size).
    pub fn reg_phys(&self, n: Node, i: usize) -> Option<(u64, u64)> {
        let (a, s) = self.reg(n).nth(i)?;
        Some((self.translate(self.parent(n)?, a)?, s))
    }

    /// The interrupt controller `n`'s interrupts go to: `interrupt-parent`,
    /// inherited from the nearest ancestor that has one.
    pub fn interrupt_parent(&self, n: Node) -> Option<Node> {
        let mut cur = Some(n);
        while let Some(c) = cur {
            if let Some(ph) = self.prop_u32(c, "interrupt-parent") {
                return self.by_phandle(ph);
            }
            cur = self.parent(c);
        }
        None
    }

    /// Specifier `i` of `n`'s `interrupts`, in its controller's
    /// `#interrupt-cells` format (at most 4 cells).
    pub fn interrupt(&self, n: Node, i: usize) -> Option<([u32; 4], usize)> {
        let ctrl = self.interrupt_parent(n)?;
        let nc = self.prop_u32(ctrl, "#interrupt-cells")? as usize;
        let val = self.prop(n, "interrupts")?.value;
        if nc == 0 || nc > 4 {
            return None;
        }
        let mut spec = [0u32; 4];
        for (k, s) in spec.iter_mut().enumerate().take(nc) {
            *s = be32(val, (i * nc + k) * 4)?;
        }
        Some((spec, nc))
    }

    /// The rows of `n`'s `interrupt-map`. A row's child part is `n`'s
    /// `#address-cells` + `#interrupt-cells`; its parent part is that
    /// controller's `#address-cells` (0 if absent) + `#interrupt-cells`.
    pub fn interrupt_map(&self, n: Node) -> impl Iterator<Item = MapEntry> + '_ {
        let map = self.prop(n, "interrupt-map").map_or(&[][..], |p| p.value);
        let child_cells = self.prop_u32(n, "#address-cells").unwrap_or(0) as usize
            + self.prop_u32(n, "#interrupt-cells").unwrap_or(1) as usize;
        let mut cell = 0usize;
        core::iter::from_fn(move || {
            if child_cells > 4 || (cell + child_cells + 1) * 4 > map.len() {
                return None;
            }
            let mut e = MapEntry { child_cells, ..MapEntry::default() };
            for k in 0..child_cells {
                e.child[k] = be32(map, (cell + k) * 4)?;
            }
            cell += child_cells;
            e.parent = be32(map, cell * 4)?;
            cell += 1;
            let ctrl = self.by_phandle(e.parent)?;
            let pac = self.prop_u32(ctrl, "#address-cells").unwrap_or(0) as usize;
            let pic = self.prop_u32(ctrl, "#interrupt-cells")? as usize;
            if pic > 4 {
                return None;
            }
            cell += pac;
            e.spec_cells = pic;
            for k in 0..pic {
                e.spec[k] = be32(map, (cell + k) * 4)?;
            }
            cell += pic;
            Some(e)
        })
    }

    /// The header's `/memreserve/` entries (address, size).
    pub fn mem_reserve(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let mut p = self.rsvmap;
        core::iter::from_fn(move || {
            let a = be64(self.blob, p)?;
            let s = be64(self.blob, p + 8)?;
            p += 16;
            if a == 0 && s == 0 {
                None
            } else {
                Some((a, s))
            }
        })
    }
}
