// Contains code translated from C++ to Rust in 2026 from Overpass API,
// Copyright 2008-2018 Roland Olbricht et al. Modified by Chavdar Dutsov.
// GNU Affero General Public License, version 3 or later. See LICENSE and NOTICE.

// libstdc++ `std::sort` (introsort + final insertion sort). The order of
// elements that compare equal must match the C++ binary.

const S_THRESHOLD: usize = 16;

pub(super) fn sort<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], lt: &F) {
    let n = v.len();
    if n == 0 {
        return;
    }
    let lg = (usize::BITS - 1 - n.leading_zeros()) as usize;
    introsort_loop(v, 0, n, lg * 2, lt);
    final_insertion_sort(v, 0, n, lt);
}

fn introsort_loop<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, mut last: usize, mut depth: usize, lt: &F) {
    while last - first > S_THRESHOLD {
        if depth == 0 {
            make_heap(v, first, last, lt);
            sort_heap(v, first, last, lt);
            return;
        }
        depth -= 1;
        let cut = unguarded_partition_pivot(v, first, last, lt);
        introsort_loop(v, cut, last, depth, lt);
        last = cut;
    }
}

fn unguarded_partition_pivot<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, last: usize, lt: &F) -> usize {
    let mid = first + (last - first) / 2;
    move_median_to_first(v, first, first + 1, mid, last - 1, lt);
    unguarded_partition(v, first + 1, last, first, lt)
}

fn move_median_to_first<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], result: usize, a: usize, b: usize, c: usize, lt: &F) {
    if lt(&v[a], &v[b]) {
        if lt(&v[b], &v[c]) {
            v.swap(result, b);
        } else if lt(&v[a], &v[c]) {
            v.swap(result, c);
        } else {
            v.swap(result, a);
        }
    } else if lt(&v[a], &v[c]) {
        v.swap(result, a);
    } else if lt(&v[b], &v[c]) {
        v.swap(result, c);
    } else {
        v.swap(result, b);
    }
}

fn unguarded_partition<T: Copy, F: Fn(&T, &T) -> bool>(
    v: &mut [T],
    mut first: usize,
    mut last: usize,
    pivot: usize,
    lt: &F,
) -> usize {
    let end = last;
    loop {
        while first < end && lt(&v[first], &v[pivot]) {
            first += 1;
        }
        last -= 1;
        while last > 0 && lt(&v[pivot], &v[last]) {
            last -= 1;
        }
        if first >= last {
            return first;
        }
        v.swap(first, last);
        first += 1;
    }
}

fn final_insertion_sort<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, last: usize, lt: &F) {
    if last - first > S_THRESHOLD {
        insertion_sort(v, first, first + S_THRESHOLD, lt);
        for i in first + S_THRESHOLD..last {
            unguarded_linear_insert(v, i, lt);
        }
    } else {
        insertion_sort(v, first, last, lt);
    }
}

fn insertion_sort<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, last: usize, lt: &F) {
    if first == last {
        return;
    }
    for i in first + 1..last {
        if lt(&v[i], &v[first]) {
            let val = v[i];
            v.copy_within(first..i, first + 1);
            v[first] = val;
        } else {
            unguarded_linear_insert(v, i, lt);
        }
    }
}

fn unguarded_linear_insert<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], mut last: usize, lt: &F) {
    let val = v[last];
    while last > 0 && lt(&val, &v[last - 1]) {
        v[last] = v[last - 1];
        last -= 1;
    }
    v[last] = val;
}

fn adjust_heap<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, mut hole: usize, len: usize, value: T, lt: &F) {
    let top = hole;
    let mut second = hole;
    while second < (len - 1) / 2 {
        second = 2 * (second + 1);
        if lt(&v[first + second], &v[first + second - 1]) {
            second -= 1;
        }
        v[first + hole] = v[first + second];
        hole = second;
    }
    if len >= 2 && (len & 1) == 0 && second == (len - 2) / 2 {
        second = 2 * (second + 1);
        v[first + hole] = v[first + second - 1];
        hole = second - 1;
    }
    // __push_heap
    let mut parent = (hole as isize - 1) / 2;
    while hole > top && lt(&v[first + parent as usize], &value) {
        v[first + hole] = v[first + parent as usize];
        hole = parent as usize;
        parent = (hole as isize - 1) / 2;
    }
    v[first + hole] = value;
}

fn make_heap<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, last: usize, lt: &F) {
    if last - first < 2 {
        return;
    }
    let len = last - first;
    let mut parent = (len - 2) / 2;
    loop {
        let value = v[first + parent];
        adjust_heap(v, first, parent, len, value, lt);
        if parent == 0 {
            return;
        }
        parent -= 1;
    }
}

fn sort_heap<T: Copy, F: Fn(&T, &T) -> bool>(v: &mut [T], first: usize, mut last: usize, lt: &F) {
    while last - first > 1 {
        last -= 1;
        let value = v[last];
        v[last] = v[first];
        adjust_heap(v, first, 0, last - first, value, lt);
    }
}
