/// Converts a series of Huffman tree bitlengths into canonical symbol bit values,
/// writing them into `symbols` without heap allocation.
pub fn lengths_to_symbols_into(lengths: &[u32], max_bits: u32, symbols: &mut [u32]) {
    assert!(max_bits <= 15);
    assert_eq!(lengths.len(), symbols.len());

    let mut bl_count = [0u32; 16];
    let mut next_code = [0u32; 16];

    // 1) Count the number of codes for each code length.
    for &length in lengths {
        assert!(length <= max_bits);
        bl_count[length as usize] += 1;
    }

    // 2) Find the numerical value of the smallest code for each code length.
    let mut code = 0;
    bl_count[0] = 0;
    for bits in 1..=max_bits as usize {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }

    // 3) Assign consecutive canonical values to all codes of the same length.
    for (sym, &len) in symbols.iter_mut().zip(lengths.iter()) {
        if len != 0 {
            *sym = next_code[len as usize];
            next_code[len as usize] += 1;
        } else {
            *sym = 0;
        }
    }
}
