fn main() {
    println!(
        "flightrec {} (proxy core {})",
        flightrec_core::version(),
        flightrec_proxy::core_version()
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions_are_aligned() {
        assert_eq!(flightrec_core::version(), flightrec_proxy::core_version());
    }
}
