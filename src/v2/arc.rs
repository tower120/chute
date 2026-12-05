use std::{
    mem::{self, ManuallyDrop},
    ops::Deref,
    ptr::NonNull,
    sync::atomic::{self, AtomicUsize, Ordering},
};

// `value` ALWAYS first.
#[repr(C)]
struct ArcInner<T: Sized>{
    value: T,
    counter: AtomicUsize
}

/// Arc with strong only counter, Size only.
///
/// Have pre-drop callback. Because of this NEVER return internal object by value.
pub struct Arc<T: DroppableArc>{
    ptr: NonNull<ArcInner<T>>,
}

impl<T: DroppableArc> Arc<T>{
    #[inline]
    pub fn new(value: T) -> Self{
        const{
            // Just a safety check.
            let offset = mem::offset_of!(ArcInner<T>, value);
            assert!(offset == 0);
        }

        let inner = ArcInner{ value, counter: AtomicUsize::new(1) };
        Self {
            ptr: unsafe{NonNull::new_unchecked(Box::into_raw(Box::new(inner)))},
        }
    }

    #[inline]
    pub fn into_raw(this: Self) -> NonNull<T> {
        let this = ManuallyDrop::new(this);
        this.ptr.cast()
    }

    #[inline]
    pub unsafe fn from_raw(this: NonNull<T>) -> Self {
        Self { ptr: this.cast() }
    }

    #[inline]
    pub fn as_non_null(this: &Self) -> NonNull<T>{
        this.ptr.cast()
    }

    #[inline]
    pub fn is_unique(this: &Self) -> bool {
        let inner: &ArcInner<T> = unsafe{ this.ptr.as_ref() };
        inner.counter.load(Ordering::Acquire) == 1
    }

    #[inline]
    pub unsafe fn inc_counter(this: NonNull<T>) {
        let inner: &ArcInner<T> = this.cast().as_ref();
        inner.counter.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub unsafe fn dec_counter(this: NonNull<T>) {
        let inner: &ArcInner<T> = this.cast().as_ref();

        // let this = unsafe{ self.ptr.as_ref() };
        let prev = inner.counter.fetch_sub(1, Ordering::Release);
        if prev == 1 {
             // See Arc::drop implementation, for this fence rationale.
            atomic::fence(Ordering::Acquire);

            // Call callback first
            DroppableArc::before_drop(this);

            // Actually drop
            unsafe{
                let ptr: *mut ArcInner<T> = this.as_ptr().cast();
                drop(Box::from_raw(ptr));
            }
        }
    }
}

impl<T: DroppableArc> Deref for Arc<T>{
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        unsafe{ &self.ptr.as_ref().value }
    }
}

impl<T: DroppableArc> Clone for Arc<T>{
    #[inline]
    fn clone(&self) -> Self {
        unsafe{ Self::inc_counter(Self::as_non_null(self)); }
        Self { ptr: self.ptr }
    }
}

impl<T: DroppableArc> Drop for Arc<T>{
    #[inline]
    fn drop(&mut self) {
        unsafe{ Self::dec_counter(Self::as_non_null(self)); }
    }
}

pub trait DroppableArc{
    /// Called right before drop.
    fn before_drop(_ptr: NonNull<Self>){}
}

#[cfg(test)]
mod tests{
    use super::*;

    #[test]
    fn test(){
        struct S{
            str: String
        }

        impl DroppableArc for S{
            fn before_drop(ptr: NonNull<Self>) {
                let this = unsafe{ptr.as_ref()};
                println!("Dropping {:}", &this.str);
            }
        }

        let s0 = Arc::new(S{str: String::from("STRING")});
        let s1 = s0.clone();

        drop(s0);
        drop(s1);
    }
}