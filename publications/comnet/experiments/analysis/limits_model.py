import statistics

BYTES_PER_MESSAGE = 312.8
DEFAULT_WINDOW = 262_144
DEFAULT_STREAM_LIMIT = 100


def transport_bound(strategy, topics, stream_limit, window, rtt):
    if strategy == "per-publish":
        return stream_limit / rtt
    streams = 1 if strategy == "control-only" else topics
    return streams * window / rtt / BYTES_PER_MESSAGE


def rate_ceiling(cells):
    if not cells:
        return None
    ceiling = max(rate for _, rate in cells)
    tried = set()
    while ceiling not in tried:
        tried.add(ceiling)
        unbound = [rate for bound, rate in cells if bound >= ceiling]
        if not unbound:
            return None
        ceiling = statistics.median(unbound)
    return ceiling


def predicted_rate(bound, ceiling):
    return bound if ceiling is None else min(bound, ceiling)
