pub(super) fn crossed(event: u16, old: u16, new: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

#[cfg(test)]
mod tests {
    use super::crossed;

    #[test]
    fn notification_threshold_including_wrap() {
        assert!(crossed(0, 0, 1));
        assert!(!crossed(1, 0, 1));
        assert!(crossed(u16::MAX, u16::MAX - 1, 1));
        assert!(crossed(0, u16::MAX - 1, 1));
        assert!(!crossed(1, u16::MAX - 1, 1));
        assert!(!crossed(4, 5, 5));
    }
}
