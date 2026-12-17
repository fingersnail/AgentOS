//! In-place min-heap operations. User comparison may run Python and mutate
//! the heap, so no list reference survives a call to the interpreter.
use super::*;
use Object::Seq;
use V::*;
impl Vm<'_> {
    fn heap_list(&mut self, id: usize) -> R<&mut Vec<V>> {
        match &mut self.arena[id] {
            Seq('[', xs) => Ok(xs),
            _ => Err("TypeError: heap must be a list".into()),
        }
    }

    fn less_at(&mut self, id: usize, i: usize, j: usize) -> R<bool> {
        let xs = self.heap_list(id)?;
        let len = xs.len();
        let (a, b) = (xs[i].clone(), xs[j].clone());
        let cmp = self.bin("<", a, b)?;
        if self.heap_list(id)?.len() != len {
            return Err("RuntimeError: heap changed size during comparison".into());
        }
        Ok(self.truth(&cmp))
    }

    fn rise(&mut self, id: usize, start: usize, mut i: usize) -> R<()> {
        while i > start {
            let parent = (i - 1) / 2;
            if !self.less_at(id, i, parent)? {
                break;
            }
            self.heap_list(id)?.swap(i, parent);
            i = parent;
        }
        Ok(())
    }

    fn sink(&mut self, id: usize, start: usize) -> R<()> {
        let len = self.heap_list(id)?.len();
        let mut i = start;
        while 2 * i + 1 < len {
            let mut child = 2 * i + 1;
            if child + 1 < len && !self.less_at(id, child, child + 1)? {
                child += 1
            }
            self.heap_list(id)?.swap(i, child);
            i = child;
        }
        self.rise(id, start, i)
    }

    pub fn heap(&mut self, name: &str, args: &[V]) -> R<V> {
        let id = args.first().ok_or("TypeError: heap required")?.id()?;
        let len = self.heap_list(id)?.len();
        match (name, args.len()) {
            ("heapq.heappush", 2) => {
                limited(len + 1, ITEMS)?;
                self.charge(core::mem::size_of::<V>())?;
                self.heap_list(id)?.push(args[1].clone());
                self.rise(id, 0, len)?;
                Ok(Nil)
            }
            ("heapq.heappop", 1) => {
                if len == 0 {
                    return Err("IndexError: index out of range".into());
                }
                let v = self.heap_list(id)?.swap_remove(0);
                if len > 1 {
                    self.sink(id, 0)?;
                }
                Ok(v)
            }
            ("heapq.heapify", 1) => {
                for i in (0..len / 2).rev() {
                    self.sink(id, i)?;
                }
                Ok(Nil)
            }
            _ => Err("TypeError: invalid heap arguments".into()),
        }
    }
}
