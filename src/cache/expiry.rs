//! One expiry index per cache, independent of recency. Monotonic deadlines
//! append to a linked list in O(1). The first out-of-order write converts the
//! already sorted list into an indexed 4-ary heap, without a sorting pass.
use super::{Instant, NONE, Slot};

type Slots<T, K> = [Option<Slot<T, K>>];
type Deadline = (Instant, u32);

pub(super) enum Expiry {
    Ordered { head: u32, tail: u32 },
    Heap(Vec<Deadline>),
}

fn slot<T, K>(slots: &Slots<T, K>, idx: u32) -> &Slot<T, K> {
    slots[idx as usize].as_ref().expect("occupied slot")
}

fn slot_mut<T, K>(slots: &mut Slots<T, K>, idx: u32) -> &mut Slot<T, K> {
    slots[idx as usize].as_mut().expect("occupied slot")
}

impl Expiry {
    pub(super) fn new() -> Self {
        Self::Ordered {
            head: NONE,
            tail: NONE,
        }
    }

    pub(super) fn first<T, K>(&self, slots: &Slots<T, K>) -> Option<Deadline> {
        match self {
            Self::Ordered { head: NONE, .. } => None,
            Self::Ordered { head, .. } => Some((slot(slots, *head).expires, *head)),
            Self::Heap(heap) => heap.first().copied(),
        }
    }

    pub(super) fn insert<T, K>(&mut self, slots: &mut Slots<T, K>, idx: u32, count: usize) {
        let deadline = slot(slots, idx).expires;
        let heap = match self {
            Self::Ordered { head, tail } => {
                if *tail == NONE || deadline >= slot(slots, *tail).expires {
                    let entry = slot_mut(slots, idx);
                    entry.exp_prev = *tail;
                    entry.exp_next = NONE;
                    if *tail != NONE {
                        slot_mut(slots, *tail).exp_next = idx;
                    } else {
                        *head = idx;
                    }
                    *tail = idx;
                    return;
                }
                let mut heap = Self::upgrade(slots, *head, count);
                push(&mut heap, slots, (deadline, idx));
                *self = Self::Heap(heap);
                return;
            }
            Self::Heap(heap) => heap,
        };
        push(heap, slots, (deadline, idx));
    }

    #[cold]
    fn upgrade<T, K>(slots: &mut Slots<T, K>, mut idx: u32, count: usize) -> Vec<Deadline> {
        let mut heap = Vec::with_capacity(count);
        while idx != NONE {
            let entry = slot_mut(slots, idx);
            entry.exp_prev = heap.len() as u32;
            heap.push((entry.expires, idx));
            idx = entry.exp_next;
            entry.exp_next = NONE;
        }
        heap
    }

    pub(super) fn remove<T, K>(&mut self, slots: &mut Slots<T, K>, idx: u32) {
        let entry = slot(slots, idx);
        match self {
            Self::Ordered { head, tail } => {
                let (prev, next) = (entry.exp_prev, entry.exp_next);
                if prev != NONE {
                    slot_mut(slots, prev).exp_next = next;
                } else {
                    *head = next;
                }
                if next != NONE {
                    slot_mut(slots, next).exp_prev = prev;
                } else {
                    *tail = prev;
                }
            }
            Self::Heap(heap) => {
                let pos = entry.exp_prev as usize;
                let last = heap.pop().expect("non-empty expiry heap");
                if pos < heap.len() {
                    heap[pos] = last;
                    if pos > 0 && last.0 < heap[(pos - 1) >> 2].0 {
                        sift_up(heap, slots, pos);
                    } else {
                        sift_down(heap, slots, pos);
                    }
                }
            }
        }
    }

    pub(super) fn update<T, K>(
        &mut self,
        slots: &mut Slots<T, K>,
        idx: u32,
        old: Instant,
        count: usize,
    ) {
        let entry = slot(slots, idx);
        if entry.expires == old {
            return;
        }
        match self {
            Self::Ordered { .. } => {
                self.remove(slots, idx);
                self.insert(slots, idx, count);
            }
            Self::Heap(heap) => {
                let pos = entry.exp_prev as usize;
                heap[pos].0 = entry.expires;
                if entry.expires < old {
                    sift_up(heap, slots, pos);
                } else {
                    sift_down(heap, slots, pos);
                }
            }
        }
    }
}

fn push<T, K>(heap: &mut Vec<Deadline>, slots: &mut Slots<T, K>, item: Deadline) {
    let pos = heap.len();
    heap.push(item);
    sift_up(heap, slots, pos);
}

fn set<T, K>(heap: &mut [Deadline], slots: &mut Slots<T, K>, pos: usize, item: Deadline) {
    heap[pos] = item;
    slot_mut(slots, item.1).exp_prev = pos as u32;
}

fn sift_up<T, K>(heap: &mut [Deadline], slots: &mut Slots<T, K>, mut pos: usize) {
    let item = heap[pos];
    while pos > 0 {
        let parent = (pos - 1) >> 2;
        let other = heap[parent];
        if item.0 >= other.0 {
            break;
        }
        set(heap, slots, pos, other);
        pos = parent;
    }
    set(heap, slots, pos, item);
}

fn sift_down<T, K>(heap: &mut [Deadline], slots: &mut Slots<T, K>, mut pos: usize) {
    let item = heap[pos];
    loop {
        let first = (pos << 2) + 1;
        if first >= heap.len() {
            break;
        }
        let stop = (first + 4).min(heap.len());
        let mut smallest = first;
        for child in first + 1..stop {
            if heap[child].0 < heap[smallest].0 {
                smallest = child;
            }
        }
        let other = heap[smallest];
        if other.0 >= item.0 {
            break;
        }
        set(heap, slots, pos, other);
        pos = smallest;
    }
    set(heap, slots, pos, item);
}
