"""Shared identity and ordering checks for paired Linux measurements."""


def evidence(headers, intervals):
    a, b, c, d = headers
    if (a != c or b != d or a['build'] == b['build'] or dict(a, build=b['build']) != b
            or any(left[1] >= right[0] for left, right in zip(intervals, intervals[1:]))):
        raise ValueError('unmatched measurements')
    return {key: a[key] for key in ('scenario', 'session', 'kernel', 'hz')} | {
        'baseline_build': a['build'], 'candidate_build': b['build'], 'windows_ns': intervals}
