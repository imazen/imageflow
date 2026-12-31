use std::cell::*;
use std::fmt;
use std::marker::PhantomData;
use std::ptr::NonNull;

/// Owns a heap-allocated `T` via `NonNull<T>` obtained from `Box::into_raw`.
///
/// Storing `Box<T>` inside a `Vec` after deriving a raw pointer from the `Box`
/// is flagged by Miri under Rust's experimental Stacked Borrows and Tree
/// Borrows aliasing models, because moving a `Box<T>` asserts uniqueness over
/// its allocation. At the machine level the heap address is valid and stable
/// (not a memory error, not a security issue, and not a bug in existing
/// binaries), so this is a preventative fix to keep Miri clean and avoid
/// relying on behavior future `noalias` optimizations could break. Keeping the
/// raw pointer from `Box::into_raw` avoids `Box` uniqueness retags until `Drop`.
struct OwnedRaw<T> {
    ptr: NonNull<T>,
    _own: PhantomData<T>,
}

// SAFETY: `OwnedRaw<T>` has exclusive ownership of its heap allocation, matching `Box<T>`.
unsafe impl<T: Send> Send for OwnedRaw<T> {}
// SAFETY: Shared access to `OwnedRaw<T>` only exposes `&T`, matching `Box<T>`.
unsafe impl<T: Sync> Sync for OwnedRaw<T> {}

impl<T> OwnedRaw<T> {
    #[inline]
    // Audited raw ownership for Miri Stacked/Tree Borrows soundness; unconditionally
    // reclaimed via `Box::from_raw` in `Drop for OwnedRaw<T>`.
    #[allow(clippy::disallowed_methods)]
    fn new(value: T) -> Self {
        let raw = Box::into_raw(Box::new(value));
        // SAFETY: `Box::into_raw` always returns a non-null, aligned pointer.
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        OwnedRaw { ptr, _own: PhantomData }
    }

    #[inline]
    fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr() as *const T
    }
}

impl<T> Drop for OwnedRaw<T> {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was created by `Box::into_raw` and dropping
        // `OwnedRaw<T>` only occurs under `&mut AppendOnlySet<T>` (or when
        // the set itself is dropped), so no live references to `T` remain.
        unsafe {
            drop(Box::from_raw(self.ptr.as_ptr()));
        }
    }
}

impl<T: fmt::Debug> fmt::Debug for OwnedRaw<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: `self` owns the live allocation for the duration of `&self`.
        fmt::Debug::fmt(unsafe { self.ptr.as_ref() }, f)
    }
}

impl<T: Clone> Clone for OwnedRaw<T> {
    fn clone(&self) -> Self {
        // SAFETY: `self` owns the live allocation for the duration of `&self`.
        OwnedRaw::new(unsafe { self.ptr.as_ref() }.clone())
    }
}

impl<T: PartialEq> PartialEq for OwnedRaw<T> {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: Both allocations are live for the duration of `&self`/`&other`.
        unsafe { self.ptr.as_ref() == other.ptr.as_ref() }
    }
}

impl<T: Eq> Eq for OwnedRaw<T> {}

/// Provides interior mutability for a add-only set.
/// Items can be added (a reference is returned)
/// References can be looked up via a pointer to the item
#[derive(Debug, Clone, PartialEq)]
pub struct AppendOnlySet<T> {
    slots: RefCell<Vec<OwnedRaw<T>>>,
}
impl<T> AppendOnlySet<T> {
    pub fn with_capacity(slots: usize) -> AppendOnlySet<T> {
        AppendOnlySet { slots: RefCell::new(Vec::with_capacity(slots)) }
    }
    // &T's lifetime can't exceed that of AppendOnlySet's
    pub fn add(&self, value: T) -> &T {
        // Heap-allocating T via Box::into_raw gives a stable address even when
        // the backing Vec reallocates, without moving a unique Box after
        // deriving pointers to it.
        let owned = OwnedRaw::new(value);
        let ptr = owned.ptr;
        self.slots.borrow_mut().push(owned);
        // SAFETY: `owned` is now stored in `self.slots` and cannot be dropped
        // while `&self` is borrowed, so `ptr` stays valid for the lifetime of `&self`.
        unsafe { ptr.as_ref() }
    }

    // We return a reference to the cell
    // First match wins; multiple matches would indicate that two allocations had
    // the same address.
    // Pointer is never dereferenced
    pub fn get_reference(&self, ptr: *const T) -> Option<&T> {
        for item in self.slots.borrow().iter() {
            if std::ptr::eq(ptr, item.as_ptr()) {
                let matched = item.ptr;
                // SAFETY: `item` lives in `self.slots` for the lifetime of `&self`.
                return Some(unsafe { matched.as_ref() });
            }
        }
        None
    }
    // Pointer is never dereferenced
    pub fn contains(&self, item: *const T) -> bool {
        self.get_reference(item).is_some()
    }

    /// Remove and drop all entries.
    ///
    /// Safe because `&mut self` guarantees no outstanding `&T` references exist.
    pub fn clear(&mut self) {
        self.slots.get_mut().clear();
    }

    pub fn iter(&self) -> IterAppendOnlySet<'_, T> {
        IterAppendOnlySet { set: self, index: 0 }
    }
}

pub struct IterAppendOnlySet<'a, T: 'a> {
    set: &'a AppendOnlySet<T>,
    index: usize,
}

impl<'a, T> Iterator for IterAppendOnlySet<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        let vec_ref = self.set.slots.borrow();
        let result = vec_ref.get(self.index).map(|item| {
            let ptr = item.ptr;
            // SAFETY: `item` lives in `self.set.slots` for `'a`, outliving `vec_ref`.
            unsafe { ptr.as_ref() }
        });
        self.index += 1;
        result
    }
}

/// Provides a simple set which has interior mutability.
/// Removal is offered, but can fail at runtime if there is an active borrow.
/// Removal leaves holes, and there is no way to reclaim that space.
///
///
#[derive(Debug, Clone, PartialEq)]
pub struct AddRemoveSet<T> {
    inner: AppendOnlySet<RefCell<Option<T>>>,
}
impl<T> AddRemoveSet<T> {
    pub fn with_capacity(slots: usize) -> AddRemoveSet<T> {
        AddRemoveSet { inner: AppendOnlySet::with_capacity(slots) }
    }
    pub fn add(&self, value: T) -> Ref<'_, T> {
        Ref::map(self.inner.add(RefCell::new(Some(value))).borrow(), |t| t.as_ref().unwrap())
    }
    pub fn add_mut(&self, value: T) -> RefMut<'_, T> {
        RefMut::map(self.inner.add(RefCell::new(Some(value))).borrow_mut(), |t| t.as_mut().unwrap())
    }

    pub fn iter(&self) -> IterAddRemoveSet<'_, T> {
        IterAddRemoveSet { inner: self.inner.iter() }
    }

    pub fn iter_mut(&self) -> IterMutAddRemoveSet<'_, T> {
        IterMutAddRemoveSet { inner: self.inner.iter() }
    }

    pub fn mut_clear(&mut self) {
        self.inner.clear();
    }

    pub fn clear(&self) -> Result<(), BorrowMutError> {
        for refcell in self.inner.iter() {
            let mut ref_obj = refcell.try_borrow_mut()?;
            *ref_obj = None;
        }
        Ok(())
    }

    /// Ok(true) - removed. Ok(false) - certainly didn't exist. Err() - either borrowed or didn't exist (unknowable)
    pub fn try_remove(&self, v: *const T) -> Result<bool, BorrowMutError> {
        match self.try_get_option_reference_mut(v)? {
            Some(mut ref_obj) => {
                *ref_obj = None;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub fn try_contains(&self, v: *const T) -> Result<bool, BorrowError> {
        self.try_get_reference(v).map(|opt| opt.is_some())
    }

    pub fn try_get_reference(&self, v: *const T) -> Result<Option<Ref<'_, T>>, BorrowError> {
        let mut last_error = None;
        for refcell in self.inner.iter() {
            match refcell.try_borrow() {
                Ok(ref_obj) => {
                    let other_ptr = ref_obj.as_ref().map(|v| v as *const T);
                    if Some(v) == other_ptr {
                        return Ok(Some(Ref::map(ref_obj, |r| r.as_ref().unwrap())));
                    }
                }
                Err(e) => {
                    last_error = Some(e);
                }
            }
        }
        if let Some(last_error) = last_error {
            Err(last_error)
        } else {
            Ok(None)
        }
    }
    pub fn try_get_reference_mut(
        &self,
        v: *const T,
    ) -> Result<Option<RefMut<'_, T>>, BorrowMutError> {
        self.try_get_option_reference_mut(v).map(|opt| {
            opt.and_then(|ref_obj| {
                if ref_obj.is_some() {
                    Some(RefMut::map(ref_obj, |r| r.as_mut().unwrap()))
                } else {
                    None
                }
            })
        })
    }
    fn try_get_option_reference_mut(
        &self,
        v: *const T,
    ) -> Result<Option<RefMut<'_, Option<T>>>, BorrowMutError> {
        let mut last_error = None;
        for refcell in self.inner.iter() {
            match refcell.try_borrow_mut() {
                Ok(ref_obj) => {
                    if ref_obj.is_some() && std::ptr::eq(ref_obj.as_ref().unwrap(), v) {
                        return Ok(Some(ref_obj));
                    }
                }
                Err(e) => {
                    last_error = Some(e);
                }
            }
        }
        if let Some(last_error) = last_error {
            Err(last_error)
        } else {
            Ok(None)
        }
    }
}

pub struct IterAddRemoveSet<'a, T: 'a> {
    inner: IterAppendOnlySet<'a, RefCell<Option<T>>>,
}

impl<'a, T> Iterator for IterAddRemoveSet<'a, T> {
    type Item = Result<Ref<'a, T>, BorrowError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.inner.next() {
            None => None,
            Some(cell) => match cell.try_borrow() {
                Ok(ref_obj) => {
                    if ref_obj.is_none() {
                        None
                    } else {
                        Some(Ok(Ref::map(ref_obj, |r| r.as_ref().unwrap())))
                    }
                }
                Err(e) => Some(Err(e)),
            },
        }
    }
}

pub struct IterMutAddRemoveSet<'a, T: 'a> {
    inner: IterAppendOnlySet<'a, RefCell<Option<T>>>,
}

impl<'a, T> Iterator for IterMutAddRemoveSet<'a, T> {
    type Item = Result<RefMut<'a, T>, BorrowMutError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.inner.next() {
            None => None,
            Some(cell) => match cell.try_borrow_mut() {
                Ok(ref_obj) => {
                    if ref_obj.is_none() {
                        None
                    } else {
                        Some(Ok(RefMut::map(ref_obj, |r| r.as_mut().unwrap())))
                    }
                }
                Err(e) => Some(Err(e)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, PartialEq, Debug)]
    struct Container {
        objects: AppendOnlySet<RefCell<Option<Child>>>,
        b: AddRemoveSet<Child>,
    }
    impl Container {
        pub fn new() -> Container {
            Container {
                objects: AppendOnlySet::with_capacity(4),
                b: AddRemoveSet::with_capacity(1),
            }
        }

        pub fn add_child_get_cell(&self) -> &RefCell<Option<Child>> {
            self.objects.add(RefCell::new(Some(Child {})))
        }

        pub fn add_child_get_ref(&self) -> RefMut<'_, Option<Child>> {
            self.objects.add(RefCell::new(Some(Child {}))).borrow_mut()
        }
    }

    #[derive(Clone, PartialEq, Debug)]
    struct Child {}
    impl Child {
        pub fn do_a_thing(&mut self, _: &Container) {}
    }

    #[test]
    fn test_sets_with_interior_mutability() {
        let g = Container::new();

        let child = g.add_child_get_cell();
        child.borrow_mut().as_mut().unwrap().do_a_thing(&g);
        assert_eq!(g.objects.get_reference(child as *const RefCell<Option<Child>>), Some(child));
        assert!(g.objects.contains(child));
        let mut c2 = g.add_child_get_ref();
        assert!(g.objects.contains(child));
        c2.as_mut().unwrap().do_a_thing(&g);

        let c3_ptr;
        {
            let c3 = g.b.add(Child {});
            c3_ptr = &*c3 as *const Child;
            g.b.add_mut(Child {}).do_a_thing(&g);
            for _ in 0..30 {
                let addl_ptr;
                {
                    let mut addl = g.b.add_mut(Child {});
                    addl.do_a_thing(&g);
                    addl_ptr = &*addl as *const Child;
                }
                assert!(g.b.try_contains(&*c3).unwrap());
                assert!(g.b.try_remove(addl_ptr).unwrap());
                assert!(!g.b.try_contains(addl_ptr).unwrap());
            }
        }
        assert!(g.b.try_remove(c3_ptr).unwrap());
        assert!(!g.b.try_contains(c3_ptr).unwrap());
    }

    #[test]
    fn test_aliasing_across_reallocation_iter_and_drop() {
        use std::rc::Rc;

        fn assert_send<T: Send>() {}
        assert_send::<AppendOnlySet<i32>>();
        assert_send::<AddRemoveSet<Vec<u8>>>();

        struct DropCounter(Rc<Cell<usize>>, usize);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        {
            let mut set: AddRemoveSet<DropCounter> = AddRemoveSet::with_capacity(1);
            let first = set.add(DropCounter(drops.clone(), 1));
            let mut second = set.add_mut(DropCounter(drops.clone(), 2));
            let first_ptr: *const DropCounter = &*first;

            // Force multiple backing Vec reallocations while references remain live.
            for i in 3..35 {
                let _ = set.add(DropCounter(drops.clone(), i));
            }

            // Mutate through existing RefMut after reallocations and iterations.
            second.1 = 200;
            let mut seen_first = false;
            for item in set.iter() {
                if let Ok(r) = item
                    && std::ptr::eq(&*r, first_ptr)
                {
                    assert_eq!(r.1, 1);
                    seen_first = true;
                }
            }
            assert!(seen_first);
            assert!(set.try_contains(first_ptr).unwrap());
            drop(first);
            drop(second);

            // Iterate mutably over all live entries (matches Tree Borrows reproducer).
            let mut count = 0usize;
            for item in set.iter_mut() {
                let mut r = item.unwrap();
                r.1 += 1;
                count += 1;
            }
            assert_eq!(count, 34);

            // mut_clear drops everything once; dropping `set` afterward must not double-free.
            set.mut_clear();
            assert_eq!(drops.get(), 34);
        }
        assert_eq!(drops.get(), 34);
    }

    #[test]
    fn test_clone_eq_debug_and_zst() {
        let a = AppendOnlySet::with_capacity(1);
        let r1 = a.add(10u32);
        let r2 = a.add(20u32);
        assert_eq!((*r1, *r2), (10, 20));
        let b = a.clone();
        assert_eq!(a, b);
        assert!(!format!("{a:?}").is_empty());

        let z = AppendOnlySet::with_capacity(0);
        let z1 = z.add(());
        let z2 = z.add(());
        assert_eq!((z1, z2), (&(), &()));
    }
}
