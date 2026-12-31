// The steps to reach 1 by the rule of Collatz, with all the halves at once.
fn value(n: u64) -> u32 {
    var x = n;
    var steps = 0u;
    while x > 1lu {
        if (x & 1lu) == 1lu { x = 3lu * x + 1lu; steps++; }
        let low = u32(x);
        let zeros = select(countTrailingZeros(low), 32u, low == 0u);
        x = x >> zeros;
        steps += zeros;
    }
    return steps;
}
