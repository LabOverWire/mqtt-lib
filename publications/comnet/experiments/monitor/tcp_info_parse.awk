BEGIN {
    OFS = ","
    nkeys = split("rto rtt rttvar cwnd ssthresh unacked retrans_cur retrans_total lost backoff bytes_sent bytes_retrans segs_out data_segs_out delivered", keys, " ")
    split("TCPTimeouts TCPLossProbes TCPFastRetrans TCPSpuriousRTOs TCPLostRetransmit", counter_names, " ")
}

FNR == NR {
    if ($1 == "TcpExt:") {
        if (!have_names) {
            for (i = 2; i <= NF; i++) name[i] = $i
            have_names = 1
        } else {
            for (i = 2; i <= NF; i++) ext[name[i]] = $i
        }
    }
    next
}

function counters(    out, c) {
    out = ""
    for (c = 1; c <= 5; c++) out = out OFS (ext[counter_names[c]] + 0)
    return out
}

function reset_conn(    k) {
    local_addr = ""
    peer_addr = ""
    for (k = 1; k <= nkeys; k++) v[keys[k]] = 0
}

function emit(    line, k) {
    if (local_addr == "") return
    line = ts OFS local_addr OFS peer_addr
    for (k = 1; k <= nkeys; k++) line = line OFS v[keys[k]]
    print line counters()
    emitted++
}

/^[^ \t]/ {
    emit()
    reset_conn()
    for (i = 1; i <= NF; i++) {
        if ($i ~ /^\[?[0-9a-fA-F:.]+\]?:[0-9]+$/) {
            if (local_addr == "") local_addr = $i
            else if (peer_addr == "") peer_addr = $i
        }
    }
    next
}

{
    for (i = 1; i <= NF; i++) {
        n = index($i, ":")
        if (n == 0) continue
        key = substr($i, 1, n - 1)
        val = substr($i, n + 1)
        if (key == "rtt") {
            split(val, parts, "/")
            v["rtt"] = parts[1]
            v["rttvar"] = parts[2]
        } else if (key == "retrans") {
            split(val, parts, "/")
            v["retrans_cur"] = parts[1]
            v["retrans_total"] = parts[2]
        } else if (key in v) {
            v[key] = val
        }
    }
}

END {
    emit()
    if (!emitted) {
        line = ts OFS OFS
        for (k = 1; k <= nkeys; k++) line = line OFS
        print line counters()
    }
}
