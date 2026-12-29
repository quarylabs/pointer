// Arena links keep clone, traversal and drop iterative even for deep prefix chains.
#[derive(Clone, Default)]
pub(super) struct Art {
    nodes: Vec<Node>,
}

#[derive(Clone, Default)]
struct Node {
    prefix: Box<[u8]>,
    // Keys may terminate at internal nodes (including empty strings).
    ids: Vec<u64>,
    children: Children,
}

#[derive(Clone, Default)]
enum Children {
    #[default]
    Empty,
    Four(Box<[(u8, usize); 4]>),
    Sixteen(Box<[(u8, usize); 16]>),
    FortyEight(Box<Indexed>),
    Full(Box<[usize; 256]>),
}

// Node zero is the root and never a child. Indexed slots are one-based.
#[derive(Clone)]
struct Indexed {
    slots: [u8; 256],
    links: [usize; 48],
}

impl Children {
    fn get(&self, byte: u8) -> Option<usize> {
        let i = usize::from(byte);
        let small: &[(u8, usize)] = match self {
            Self::Empty => return None,
            Self::Four(a) => a.as_slice(),
            Self::Sixteen(a) => a.as_slice(),
            Self::FortyEight(a) => {
                let slot = a.slots[i].checked_sub(1)?;
                return Some(a.links[usize::from(slot)]);
            }
            Self::Full(a) => return (a[i] != 0).then_some(a[i]),
        };
        small
            .iter()
            .find(|&&(b, id)| b == byte && id != 0)
            .map(|&(_, id)| id)
    }

    fn insert(&mut self, byte: u8, child: usize) {
        debug_assert!(child != 0 && self.get(byte).is_none());
        let i = usize::from(byte);
        loop {
            let small: &mut [(u8, usize)] = match self {
                Self::Empty => {
                    *self = Self::Four(Box::default());
                    continue;
                }
                Self::Four(a) => a.as_mut_slice(),
                Self::Sixteen(a) => a.as_mut_slice(),
                Self::FortyEight(a) => {
                    if let Some(slot) = a.links.iter().position(|&n| n == 0) {
                        a.links[slot] = child;
                        a.slots[i] = slot as u8 + 1;
                        return;
                    }
                    let mut full = Box::new([0; 256]);
                    for (b, &slot) in a.slots.iter().enumerate() {
                        if slot != 0 {
                            full[b] = a.links[usize::from(slot - 1)];
                        }
                    }
                    *self = Self::Full(full);
                    continue;
                }
                Self::Full(a) => {
                    a[i] = child;
                    return;
                }
            };
            if let Some(edge) = small.iter_mut().find(|(_, id)| *id == 0) {
                *edge = (byte, child);
                return;
            }
            *self = if small.len() == 4 {
                let mut larger = Box::new([(0, 0); 16]);
                larger[..4].copy_from_slice(small);
                Self::Sixteen(larger)
            } else {
                let mut larger = Box::new(Indexed {
                    slots: [0; 256],
                    links: [0; 48],
                });
                for (slot, &(b, id)) in small.iter().enumerate() {
                    larger.slots[usize::from(b)] = slot as u8 + 1;
                    larger.links[slot] = id;
                }
                Self::FortyEight(larger)
            };
        }
    }
}

impl Art {
    pub(super) fn insert(
        &mut self,
        mut key: &[u8],
        id: u64,
    ) -> Result<(), std::collections::TryReserveError> {
        if self.nodes.is_empty() {
            self.nodes.try_reserve(1)?;
            self.nodes.push(Node::default());
        }
        let mut at = 0;
        loop {
            let node = &mut self.nodes[at];
            let shared = node
                .prefix
                .iter()
                .zip(key)
                .take_while(|(a, b)| a == b)
                .count();
            if shared < node.prefix.len() {
                let edge = node.prefix[shared];
                let mut old = std::mem::take(node);
                node.prefix = old.prefix[..shared].into();
                old.prefix = old.prefix[shared + 1..].into();
                let next = self.nodes.len();
                self.nodes.try_reserve(1)?;
                self.nodes.push(old);
                self.nodes[at].children.insert(edge, next);
            }
            let Some((&edge, rest)) = key[shared..].split_first() else {
                self.nodes[at].ids.try_reserve(1)?;
                self.nodes[at].ids.push(id);
                return Ok(());
            };
            if let Some(next) = self.nodes[at].children.get(edge) {
                at = next;
                key = rest;
            } else {
                let next = self.nodes.len();
                self.nodes.try_reserve(1)?;
                self.nodes.push(Node {
                    prefix: rest.into(),
                    ids: vec![id],
                    ..Node::default()
                });
                self.nodes[at].children.insert(edge, next);
                return Ok(());
            }
        }
    }

    pub(super) fn get(&self, mut key: &[u8]) -> Option<&[u64]> {
        let mut node = self.nodes.first()?;
        loop {
            key = key.strip_prefix(node.prefix.as_ref())?;
            let Some((&edge, rest)) = key.split_first() else {
                return (!node.ids.is_empty()).then_some(&node.ids);
            };
            node = &self.nodes[node.children.get(edge)?];
            key = rest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_prefixes_and_promote_all_fanouts() {
        let mut tree = Art::default();
        for b in 0..=255u8 {
            tree.insert(&[b, 0, 1, 2], u64::from(b)).unwrap();
            match b {
                3 => assert!(matches!(tree.nodes[0].children, Children::Four(_))),
                15 => assert!(matches!(tree.nodes[0].children, Children::Sixteen(_))),
                47 => assert!(matches!(tree.nodes[0].children, Children::FortyEight(_))),
                48 => assert!(matches!(tree.nodes[0].children, Children::Full(_))),
                _ => {}
            }
        }
        for b in 0..=255u8 {
            tree.insert(&[b, 0, 1, 3], 256).unwrap();
            assert_eq!(tree.get(&[b, 0, 1]), None);
            tree.insert(&[b, 0], 257).unwrap();
            tree.insert(&[b, 0, 1, 2], 258).unwrap();
            assert_eq!(tree.get(&[b, 0]), Some([257].as_slice()));
            assert_eq!(
                tree.get(&[b, 0, 1, 2]),
                Some([u64::from(b), 258].as_slice())
            );
            assert_eq!(tree.get(&[b, 0, 1, 3]), Some([256].as_slice()));
        }
    }
}
