/// Number of messages that was skipped.
///
/// Note, that if number of skipped messages will be > usize::MAX/2,
/// the exact number will be wrong.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct LaggedErr(pub usize);

pub trait LendingIterator{
    type Item;
    fn next(&mut self) -> Option<Result<&Self::Item, LaggedErr>>;
}
