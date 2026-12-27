//! POSIX access control lists, in the format of the `system.posix_acl_*`
//! extended attributes. The kernel enforces them; what is left to a filesystem
//! is to keep them in step with the mode and to make new files inherit them.

use super::error::{Result, refuse};

pub const ACCESS: &[u8] = b"system.posix_acl_access";
pub const DEFAULT: &[u8] = b"system.posix_acl_default";

const VERSION: u32 = 2;
const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const GROUP_OBJ: u16 = 0x04;
const GROUP: u16 = 0x08;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    tag: u16,
    perm: u16,
    id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acl(Vec<Entry>);

impl Acl {
    pub fn parse(raw: &[u8]) -> Result<Acl> {
        let Some((head, body)) = raw.split_first_chunk::<4>() else {
            return refuse(libc::EINVAL);
        };
        let (entries, rest) = body.as_chunks::<8>();
        if u32::from_le_bytes(*head) != VERSION || !rest.is_empty() {
            return refuse(libc::EINVAL);
        }
        let acl = Acl(entries
            .iter()
            .map(|e| Entry {
                tag: u16::from_le_bytes([e[0], e[1]]),
                perm: u16::from_le_bytes([e[2], e[3]]),
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            })
            .collect());
        let count = |tag| acl.0.iter().filter(|e| e.tag == tag).count();
        let known = USER_OBJ | USER | GROUP_OBJ | GROUP | MASK | OTHER;
        let valid = acl
            .0
            .iter()
            .all(|e| e.tag.count_ones() == 1 && e.tag & !known == 0 && e.perm <= 7)
            && [USER_OBJ, GROUP_OBJ, OTHER].iter().all(|&t| count(t) == 1)
            && count(MASK) <= 1
            && (count(MASK) == 1 || !acl.is_extended());
        if valid { Ok(acl) } else { refuse(libc::EINVAL) }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut raw = VERSION.to_le_bytes().to_vec();
        for e in &self.0 {
            raw.extend(e.tag.to_le_bytes());
            raw.extend(e.perm.to_le_bytes());
            raw.extend(e.id.to_le_bytes());
        }
        raw
    }

    /// Whether it says more than a mode can.
    pub fn is_extended(&self) -> bool {
        self.0.iter().any(|e| e.tag & (USER | GROUP | MASK) != 0)
    }

    /// The tag that the group bits of the mode stand for.
    fn group_class(&self) -> u16 {
        if self.0.iter().any(|e| e.tag == MASK) {
            MASK
        } else {
            GROUP_OBJ
        }
    }

    /// The permission bits of the mode that match this list.
    pub fn mode(&self) -> u32 {
        let class = self.group_class();
        self.0.iter().fold(0, |mode, e| match e.tag {
            USER_OBJ => mode | u32::from(e.perm) << 6,
            OTHER => mode | u32::from(e.perm),
            tag if tag == class => mode | u32::from(e.perm) << 3,
            _ => mode,
        })
    }

    /// Changes the entries that hold the permission bits of a mode. The function gets
    /// the permission, and the position of its bits in the mode.
    fn map_classes(mut self, f: impl Fn(u16, u32) -> u16) -> Acl {
        let class = self.group_class();
        for e in &mut self.0 {
            match e.tag {
                USER_OBJ => e.perm = f(e.perm, 6),
                OTHER => e.perm = f(e.perm, 0),
                tag if tag == class => e.perm = f(e.perm, 3),
                _ => {}
            }
        }
        self
    }

    /// The list after a chmod to `mode`.
    pub fn with_mode(self, mode: u32) -> Acl {
        self.map_classes(|_, shift| (mode >> shift & 7) as u16)
    }

    /// The access list of a file created with `mode` under this default list.
    pub fn inherit(self, mode: u32) -> Acl {
        self.map_classes(|perm, shift| perm & (mode >> shift & 7) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(entries: &[(u16, u16, u32)]) -> Acl {
        Acl(entries
            .iter()
            .map(|&(tag, perm, id)| Entry { tag, perm, id })
            .collect())
    }

    #[test]
    fn round_trips_and_refuses_garbage() {
        let a = acl(&[
            (USER_OBJ, 7, !0),
            (USER, 5, 1000),
            (GROUP_OBJ, 5, !0),
            (MASK, 5, !0),
            (OTHER, 0, !0),
        ]);
        assert_eq!(Acl::parse(&a.to_bytes()).unwrap(), a);
        assert!(Acl::parse(b"").is_err());
        assert!(Acl::parse(&a.to_bytes()[..11]).is_err());
        // A named user requires a mask.
        let bad = acl(&[
            (USER_OBJ, 7, !0),
            (USER, 5, 1000),
            (GROUP_OBJ, 5, !0),
            (OTHER, 0, !0),
        ]);
        assert!(Acl::parse(&bad.to_bytes()).is_err());
    }

    #[test]
    fn mode_goes_through_the_mask() {
        let a = acl(&[
            (USER_OBJ, 7, !0),
            (USER, 7, 1000),
            (GROUP_OBJ, 5, !0),
            (MASK, 6, !0),
            (OTHER, 1, !0),
        ]);
        assert_eq!(a.mode(), 0o761);
        assert_eq!(a.clone().with_mode(0o640).mode(), 0o640);
        assert_eq!(a.inherit(0o644).mode(), 0o640);
    }
}
