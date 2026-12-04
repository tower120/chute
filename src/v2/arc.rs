use std::{
    mem::{self, ManuallyDrop},
    ptr::NonNull,
    sync::atomic::{self, AtomicUsize, Ordering},
};

// `value` ALWAYS first.
#[repr(C)]
struct ArcInner<T: Sized>{
    value: T,
    counter: AtomicUsize
}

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
    pub fn as_non_null(&self) -> NonNull<T>{
        self.ptr.cast()
    }
}

impl<T: DroppableArc> Clone for Arc<T>{
    #[inline]
    fn clone(&self) -> Self {
        let this = unsafe{ self.ptr.as_ref() };
        this.counter.fetch_add(1, Ordering::Relaxed);
        Self { ptr: self.ptr }
    }
}

impl<T: DroppableArc> Drop for Arc<T>{
    #[inline]
    fn drop(&mut self) {
        let this = unsafe{ self.ptr.as_ref() };
        let prev = this.counter.fetch_sub(1, Ordering::Release);
        if prev == 1 {
             // See Arc::drop implementation, for this fence rationale.
            atomic::fence(Ordering::Acquire);

            // Call callback first
            let ptr = self.ptr;
            let ptr: NonNull<T> = ptr.cast();
            DroppableArc::on_drop(ptr);

            // Actually drop
            unsafe{
                let ptr: *mut ArcInner<T> = ptr.as_ptr().cast();
                drop(Box::from_raw(ptr));
            }
        }
    }
}

pub trait DroppableArc{
    fn on_drop(ptr: NonNull<Self>);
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
            fn on_drop(ptr: NonNull<Self>) {
                let this = unsafe{ptr.as_ref()};
                println!("Dropping {:}", &this.str);
            }
        }

        let s0 = Arc::new(S{str: String::from("STRING")});
        let s1 = s0.clone();
    }
}