#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct LaggedErr(pub usize);

pub trait LendingIterator{
    type Item;
    fn next(&mut self) -> Option<Result<&Self::Item, LaggedErr>>;
}
