use std::{mem::{ManuallyDrop, MaybeUninit}, ops::{Deref, DerefMut}, ptr::NonNull};

/// "Aliasable" Box.
pub struct UniquePtr<T>{
    ptr: NonNull<T>
}

impl<T> UniquePtr<T>{
    pub fn new(value: T) -> Self {
        let ptr = Box::into_raw(Box::new(value));
        Self{ptr: unsafe{NonNull::new_unchecked(ptr)}}
    }

    pub fn new_uninit() -> UniquePtr<MaybeUninit<T>>{
        let ptr = Box::into_raw(Box::new_uninit());
        UniquePtr{ptr: unsafe{NonNull::new_unchecked(ptr)}}
    }

    pub fn into_raw(this: Self) -> *mut T {
        let this = ManuallyDrop::new(this);
        this.ptr.as_ptr()
    }

    pub unsafe fn from_raw(ptr: *mut T) -> Self {
        Self{ ptr: NonNull::new_unchecked(ptr) }
    }
}

impl<T> UniquePtr<MaybeUninit<T>>{
    pub unsafe fn assume_init(self) -> UniquePtr<T>{
        let this = ManuallyDrop::new(self);
        UniquePtr{
            ptr: this.ptr.cast()
        }
    }
}

impl<T> Deref for UniquePtr<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        unsafe{ self.ptr.as_ref() }
    }
}

impl<T> DerefMut for UniquePtr<T>{
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe{ self.ptr.as_mut() }
    }
}

impl<T> Drop for UniquePtr<T>{
    fn drop(&mut self) {
        unsafe{ drop(Box::from_raw(self.ptr.as_ptr())); }
    }
}

#[cfg(test)]
mod tests{
    use super::*;

    #[test]
    fn regression_heap_corruption(){
        let mut u = UniquePtr::<usize>::new_uninit();
        u.write(23);
        let _ = unsafe{ u.assume_init() };
    }
}