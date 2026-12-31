// Each order and its reverse give each arm the same mean position.
const a = ['fifo', 'rust', 'resident', 'batch', 'adaptive'];
const b = ['batch', 'resident', 'fifo', 'adaptive', 'rust'];
export const orders = [a, a.toReversed(), b, b.toReversed()];
