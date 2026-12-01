function Convert-BenchNumber {
    param($Value)
    if ($null -eq $Value -or $Value -eq "") {
        return 0.0
    }
    return [double]$Value
}

function Divide-BenchNumber {
    param($Numerator, $Denominator)
    $num = Convert-BenchNumber $Numerator
    $den = Convert-BenchNumber $Denominator
    if ($den -le 0) {
        return $null
    }
    return [Math]::Round($num / $den, 3)
}

function Divide-MibPerSecond {
    param($Bytes, $DurationMs)
    $bytesValue = Convert-BenchNumber $Bytes
    $durationValue = Convert-BenchNumber $DurationMs
    if ($bytesValue -le 0 -or $durationValue -le 0) {
        return $null
    }
    return [Math]::Round(($bytesValue / 1048576.0) / ($durationValue / 1000.0), 3)
}

function Convert-BenchInt {
    param($Value, [int]$Default = 0)
    if ($null -eq $Value -or [string]::IsNullOrWhiteSpace([string]$Value)) {
        return $Default
    }
    $parsed = 0
    if ([int]::TryParse([string]$Value, [ref]$parsed)) {
        return $parsed
    }
    return $Default
}

function Get-BenchPoolSize {
    param($Value)
    $poolSize = Convert-BenchInt $Value 0
    if ($poolSize -gt 0) {
        return $poolSize
    }
    return $null
}

function Get-CaseDirectProtocol {
    param([string]$Case)
    switch ($Case) {
        "spx-plain-direct" { return "plain-tcp" }
        "spx-tls-direct" { return "tls-tcp" }
        "spx-quic-direct" { return "quic-framed" }
        "quic-native-direct" { return "quic-native" }
        default { return $null }
    }
}

function Get-CaseTransportPolicy {
    param([string]$Case)
    switch ($Case) {
        "spx-plain-direct" { return "lab_baseline" }
        "spx-tls-direct" { return "production_direct" }
        "spx-quic-direct" { return "experimental" }
        "quic-native-direct" { return "experimental" }
        default { return $null }
    }
}

function Get-CaseTransportPolicyReason {
    param([string]$Case)
    switch ($Case) {
        "spx-plain-direct" { return "Plain TCP SPX is a lab or explicitly trusted baseline only; it is not the production default because the data path is not encrypted." }
        "spx-tls-direct" { return "TLS/TCP SPX is the production direct baseline because it keeps the stable SPX data plane while adding peer encryption and certificate identity." }
        "spx-quic-direct" { return "Framed QUIC remains experimental until throughput and recovery behavior close the gap with TLS/TCP SPX." }
        "quic-native-direct" { return "QUIC-native remains experimental until throughput and recovery behavior close the gap with TLS/TCP SPX." }
        default { return $null }
    }
}

function Get-PlanTopology {
    param($Row)
    if ($null -eq $Row.plan_before -or [string]::IsNullOrWhiteSpace([string]$Row.plan_before)) {
        return $null
    }
    try {
        $plan = [string]$Row.plan_before | ConvertFrom-Json
        if ($null -ne $plan.topology) {
            return $plan.topology
        }
    }
    catch {
    }
    return $null
}

function Get-StatusProtocol {
    param($Row)
    if ($null -eq $Row.status_after -or [string]::IsNullOrWhiteSpace([string]$Row.status_after)) {
        return $null
    }
    try {
        $status = [string]$Row.status_after | ConvertFrom-Json
        if ($null -ne $status.link -and $null -ne $status.link.health -and $null -ne $status.link.health.selected_protocol) {
            return [string]$status.link.health.selected_protocol
        }
        if ($null -ne $status.selected_protocol) {
            return [string]$status.selected_protocol
        }
        if ($null -ne $status.workers) {
            $protocols = @($status.workers | Where-Object { $_.selected_protocol } | ForEach-Object { [string]$_.selected_protocol } | Select-Object -Unique)
            if ($protocols.Count -eq 1) {
                return $protocols[0]
            }
            if ($protocols.Count -gt 1) {
                return "mixed"
            }
        }
    }
    catch {
    }
    return $null
}

function Get-TargetTopologies {
    param([object[]]$Rows)
    $topologies = New-Object System.Collections.Generic.List[object]
    foreach ($group in ($Rows | Group-Object target)) {
        $target = [string]$group.Name
        $targetRows = @($group.Group)
        $reachableDirect = @($targetRows | Where-Object {
            $null -ne (Get-CaseDirectProtocol $_.case) -and
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            [string]::IsNullOrWhiteSpace([string]$_.error_kind)
        } | ForEach-Object { Get-CaseDirectProtocol $_.case } | Where-Object { $_ } | Sort-Object -Unique)
        $failedDirect = @($targetRows | Where-Object {
            $null -ne (Get-CaseDirectProtocol $_.case) -and
            (-not [string]::IsNullOrWhiteSpace([string]$_.error_kind) -or -not [string]::IsNullOrWhiteSpace([string]$_.plan_topology_failure))
        } | ForEach-Object { Get-CaseDirectProtocol $_.case } | Where-Object { $_ } | Sort-Object -Unique)
        $sshProtocols = @($targetRows | Where-Object {
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            ($_.case -like "sshd-D*" -or $_.case -eq "spx-ssh-direct" -or $_.case -eq "ssh-native-direct")
        } | ForEach-Object {
            if ($_.case -like "sshd-D*") { "openssh-socks" } else { [string]$_.selected_protocol }
        } | Where-Object { -not [string]::IsNullOrWhiteSpace([string]$_) } | Sort-Object -Unique)

        $sshJumpChain = @()
        $sshTarget = $null
        $directCandidates = @()
        foreach ($row in $targetRows) {
            $topology = Get-PlanTopology -Row $row
            if ($null -eq $topology) {
                continue
            }
            if ($sshJumpChain.Count -eq 0 -and $null -ne $topology.ssh_jump_chain) {
                $sshJumpChain = @($topology.ssh_jump_chain | ForEach-Object { [string]$_ } | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
            }
            if ([string]::IsNullOrWhiteSpace([string]$sshTarget) -and $null -ne $topology.ssh_target) {
                $sshTarget = [string]$topology.ssh_target
            }
            if ($directCandidates.Count -eq 0 -and $null -ne $topology.direct_private_candidates) {
                $directCandidates = @($topology.direct_private_candidates | ForEach-Object {
                    if ($_.protocol -and $_.endpoint) {
                        "$($_.protocol):$($_.endpoint)"
                    } elseif ($_.endpoint) {
                        [string]$_.endpoint
                    }
                } | Where-Object { -not [string]::IsNullOrWhiteSpace([string]$_) })
            }
        }

        $topologyClass = if ($reachableDirect.Count -gt 0) {
            "direct-reachable"
        } elseif ($failedDirect.Count -gt 0 -and $sshProtocols.Count -gt 0) {
            "ssh-only"
        } elseif ($sshProtocols.Count -gt 0) {
            "ssh-reachable"
        } else {
            "unknown"
        }

        $recommended = "manual-review"
        $reason = "insufficient benchmark evidence"
        if ($topologyClass -eq "ssh-only") {
            $recommended = "ssh-fallback"
            $reason = "direct peer endpoints failed preflight/runtime checks while SSH paths succeeded"
        } elseif ($reachableDirect -contains "tls-tcp") {
            $recommended = "tls-tcp"
            $reason = "direct TLS/TCP peer transport is reachable and is the production direct default"
        } elseif ($reachableDirect -contains "plain-tcp") {
            $recommended = "plain-tcp-lab"
            $reason = "only trusted/lab plain TCP direct transport was observed as reachable"
        } elseif ($reachableDirect -contains "quic-native") {
            $recommended = "quic-native-experimental"
            $reason = "QUIC-native is reachable but remains an experimental data plane"
        } elseif ($reachableDirect -contains "quic-framed") {
            $recommended = "quic-framed-experimental"
            $reason = "framed QUIC is reachable but remains behind TCP/TLS baselines"
        }

        $topologies.Add([pscustomobject]@{
            target = $target
            topology_class = $topologyClass
            ssh_target = $sshTarget
            ssh_jump_chain = $sshJumpChain
            direct_private_candidates = $directCandidates
            reachable_direct_protocols = $reachableDirect
            failed_direct_protocols = $failedDirect
            observed_ssh_protocols = $sshProtocols
            recommended_default_transport = $recommended
            recommendation_reason = $reason
        })
    }
    return $topologies
}

function Get-PoolRecommendations {
    param([object[]]$Rows, [int]$ExpectedConcurrency)
    $recommendations = New-Object System.Collections.Generic.List[object]
    $pooledRows = @($Rows | Where-Object {
        ($_.case -like "spx-*" -or $_.case -eq "ssh-native-direct") -and
        $null -ne (Get-BenchPoolSize $_.transport_pool_size)
    })
    if ($pooledRows.Count -eq 0) {
        return $recommendations
    }
    foreach ($group in ($pooledRows | Group-Object target, case)) {
        $parts = $group.Name -split ', '
        $target = $parts[0]
        $case = $parts[1]
        $rows = @($group.Group)
        $testedPools = @($rows | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Where-Object { $null -ne $_ } | Sort-Object -Unique)
        $successful = @($rows | Where-Object {
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            (Convert-BenchInt $_.large_exit -1) -eq 0 -and
            (Convert-BenchInt $_.concurrent_ok 0) -gt 0
        })
        if ($successful.Count -eq 0) {
            $recommendations.Add([pscustomobject]@{
                target = $target
                case = $case
                transport_policy = Get-CaseTransportPolicy -Case $case
                recommended_pool_size = $null
                recommendation_basis = "no successful pool run"
                pools_tested = $testedPools
                successful_pools = @()
                selected_protocols = @()
                best_large_pool_size = $null
                best_concurrent_pool_size = $null
            })
            continue
        }

        $successfulPools = @($successful | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Where-Object { $null -ne $_ } | Sort-Object -Unique)
        $stable = @($successful | Where-Object { (Convert-BenchInt $_.concurrent_ok 0) -ge $ExpectedConcurrency })
        $largeBest = @($successful | Sort-Object `
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
            Select-Object -First 1)[0]
        $concurrentCandidates = if ($stable.Count -gt 0) { $stable } else { $successful }
        $concurrentBest = @($concurrentCandidates | Sort-Object `
            @{ Expression = { Convert-BenchInt $_.concurrent_ok 0 }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
            Select-Object -First 1)[0]

        $recommended = if ($ExpectedConcurrency -gt 1) { $concurrentBest } else { $largeBest }
        $basis = if ($ExpectedConcurrency -gt 1) {
            if ($stable.Count -gt 0) {
                "highest concurrent throughput among pools with all concurrent requests successful"
            } else {
                "highest concurrent success count/throughput; no pool completed all concurrent requests"
            }
        } else {
            "highest large-transfer throughput"
        }
        $protocols = @($successful | ForEach-Object { Get-StatusProtocol $_ } | Where-Object { $_ } | Select-Object -Unique)
        $recommendations.Add([pscustomobject]@{
            target = $target
            case = $case
            transport_policy = Get-CaseTransportPolicy -Case $case
            recommended_pool_size = Get-BenchPoolSize $recommended.transport_pool_size
            recommendation_basis = $basis
            pools_tested = $testedPools
            successful_pools = $successfulPools
            selected_protocols = $protocols
            best_large_pool_size = Get-BenchPoolSize $largeBest.transport_pool_size
            best_large_mibps = Convert-BenchNumber $largeBest.large_mibps
            best_concurrent_pool_size = Get-BenchPoolSize $concurrentBest.transport_pool_size
            best_concurrent_ok = Convert-BenchInt $concurrentBest.concurrent_ok 0
            best_concurrent_mibps = Convert-BenchNumber $concurrentBest.concurrent_mibps
        })
    }
    return $recommendations
}

function Get-PoolRecommendationsByWorkload {
    param([object[]]$Rows, [int]$ExpectedConcurrency)
    $recommendations = New-Object System.Collections.Generic.List[object]
    $workloads = @("large_transfer", "concurrent_small_flows", "mixed")
    $pooledRows = @($Rows | Where-Object {
        ($_.case -like "spx-*" -or $_.case -eq "ssh-native-direct") -and
        $null -ne (Get-BenchPoolSize $_.transport_pool_size)
    })
    if ($pooledRows.Count -eq 0) {
        return $recommendations
    }
    foreach ($group in ($pooledRows | Group-Object target, case)) {
        $parts = $group.Name -split ', '
        $target = $parts[0]
        $case = $parts[1]
        $rows = @($group.Group)
        $testedPools = @($rows | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Where-Object { $null -ne $_ } | Sort-Object -Unique)
        $successful = @($rows | Where-Object {
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            (Convert-BenchInt $_.large_exit -1) -eq 0 -and
            (Convert-BenchInt $_.concurrent_ok 0) -gt 0
        })
        if ($successful.Count -eq 0) {
            foreach ($workload in $workloads) {
                $recommendations.Add([pscustomobject]@{
                    target = $target
                    case = $case
                    workload_shape = $workload
                    transport_policy = Get-CaseTransportPolicy -Case $case
                    recommended_pool_size = $null
                    recommendation_basis = "no successful pool run"
                    pools_tested = $testedPools
                    successful_pools = @()
                    selected_protocols = @()
                    best_pool_size = $null
                    best_large_mibps = $null
                    best_concurrent_ok = $null
                    best_concurrent_mibps = $null
                })
            }
            continue
        }

        $successfulPools = @($successful | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Where-Object { $null -ne $_ } | Sort-Object -Unique)
        $stable = @($successful | Where-Object { (Convert-BenchInt $_.concurrent_ok 0) -ge $ExpectedConcurrency })
        $protocols = @($successful | ForEach-Object { Get-StatusProtocol $_ } | Where-Object { $_ } | Select-Object -Unique)

        $largeBest = @($successful | Sort-Object `
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
            Select-Object -First 1)[0]

        $concurrentCandidates = if ($stable.Count -gt 0) { $stable } else { $successful }
        $concurrentBest = @($concurrentCandidates | Sort-Object `
            @{ Expression = { Convert-BenchInt $_.concurrent_ok 0 }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
            Select-Object -First 1)[0]

        $mixedCandidates = if ($stable.Count -gt 0) { $stable } else { $successful }
        $mixedBest = @($mixedCandidates | Sort-Object `
            @{ Expression = { [Math]::Min((Convert-BenchNumber $_.large_mibps), (Convert-BenchNumber $_.concurrent_mibps)) }; Descending = $true },
            @{ Expression = { (Convert-BenchNumber $_.large_mibps) + (Convert-BenchNumber $_.concurrent_mibps) }; Descending = $true },
            @{ Expression = { Convert-BenchInt $_.concurrent_ok 0 }; Descending = $true },
            @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
            Select-Object -First 1)[0]

        $workloadRows = @(
            [pscustomobject]@{
                workload_shape = "large_transfer"
                row = $largeBest
                basis = "highest large-transfer throughput"
            },
            [pscustomobject]@{
                workload_shape = "concurrent_small_flows"
                row = $concurrentBest
                basis = if ($stable.Count -gt 0) {
                    "highest concurrent throughput among pools with all concurrent requests successful"
                } else {
                    "highest concurrent success count/throughput; no pool completed all concurrent requests"
                }
            },
            [pscustomobject]@{
                workload_shape = "mixed"
                row = $mixedBest
                basis = if ($stable.Count -gt 0) {
                    "best balanced large/concurrent throughput among pools with all concurrent requests successful"
                } else {
                    "best balanced large/concurrent throughput; no pool completed all concurrent requests"
                }
            }
        )

        foreach ($workloadRow in $workloadRows) {
            $row = $workloadRow.row
            $recommendations.Add([pscustomobject]@{
                target = $target
                case = $case
                workload_shape = $workloadRow.workload_shape
                transport_policy = Get-CaseTransportPolicy -Case $case
                recommended_pool_size = Get-BenchPoolSize $row.transport_pool_size
                recommendation_basis = $workloadRow.basis
                pools_tested = $testedPools
                successful_pools = $successfulPools
                selected_protocols = $protocols
                best_pool_size = Get-BenchPoolSize $row.transport_pool_size
                best_large_mibps = Convert-BenchNumber $row.large_mibps
                best_concurrent_ok = Convert-BenchInt $row.concurrent_ok 0
                best_concurrent_mibps = Convert-BenchNumber $row.concurrent_mibps
            })
        }
    }
    return $recommendations
}

function Get-SshNativePoolDiagnostics {
    param([object[]]$Rows)
    $diagnostics = New-Object System.Collections.Generic.List[object]
    $sshRows = @($Rows | Where-Object {
        $_.case -eq "ssh-native-direct" -and $null -ne (Get-BenchPoolSize $_.transport_pool_size)
    })
    foreach ($group in ($sshRows | Group-Object target)) {
        $target = [string]$group.Name
        $rows = @($group.Group)
        $successful = @($rows | Where-Object {
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            (Convert-BenchInt $_.large_exit -1) -eq 0 -and
            (Convert-BenchInt $_.concurrent_ok 0) -gt 0
        })
        $testedPools = @($rows | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Where-Object { $null -ne $_ } | Sort-Object -Unique)
        $largeBest = if ($successful.Count -gt 0) {
            @($successful | Sort-Object `
                @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
                @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
                @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
                Select-Object -First 1)[0]
        } else {
            $null
        }
        $concurrentBest = if ($successful.Count -gt 0) {
            @($successful | Sort-Object `
                @{ Expression = { Convert-BenchInt $_.concurrent_ok 0 }; Descending = $true },
                @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
                @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
                @{ Expression = { Convert-BenchInt $_.transport_pool_size 0 }; Descending = $false } |
                Select-Object -First 1)[0]
        } else {
            $null
        }
        $highPools = @($testedPools | Where-Object { $_ -gt 2 })
        $diagnostics.Add([pscustomobject]@{
            target = $target
            implicit_default_max_pool = 2
            tested_pools = $testedPools
            explicit_high_pools = $highPools
            best_large_pool_size = if ($null -ne $largeBest) { Get-BenchPoolSize $largeBest.transport_pool_size } else { $null }
            best_large_mibps = if ($null -ne $largeBest) { Convert-BenchNumber $largeBest.large_mibps } else { $null }
            best_concurrent_pool_size = if ($null -ne $concurrentBest) { Get-BenchPoolSize $concurrentBest.transport_pool_size } else { $null }
            best_concurrent_mibps = if ($null -ne $concurrentBest) { Convert-BenchNumber $concurrentBest.concurrent_mibps } else { $null }
            best_concurrent_ok = if ($null -ne $concurrentBest) { Convert-BenchInt $concurrentBest.concurrent_ok 0 } else { $null }
            high_pool_policy = if ($highPools.Count -gt 0) {
                "pool sizes above 2 are benchmark-only explicit experiments; implicit ssh-native defaults stay at 1/2"
            } else {
                "only implicit-safe ssh-native pools were tested"
            }
        })
    }
    return $diagnostics
}

function Set-SshVsSpxOverheadComparisons {
    param([object[]]$Rows)
    $comparisons = New-Object System.Collections.Generic.List[object]
    foreach ($group in ($Rows | Group-Object target)) {
        $target = [string]$group.Name
        $targetRows = @($group.Group)
        $poolSizes = @($targetRows | Where-Object {
            $_.case -in @("spx-ssh-direct", "ssh-native-direct") -and
            $null -ne (Get-BenchPoolSize $_.transport_pool_size)
        } | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Sort-Object -Unique)
        foreach ($pool in $poolSizes) {
            $spx = @($targetRows | Where-Object {
                $_.case -eq "spx-ssh-direct" -and (Get-BenchPoolSize $_.transport_pool_size) -eq $pool
            } | Select-Object -First 1)[0]
            $native = @($targetRows | Where-Object {
                $_.case -eq "ssh-native-direct" -and (Get-BenchPoolSize $_.transport_pool_size) -eq $pool
            } | Select-Object -First 1)[0]
            if ($null -eq $spx -or $null -eq $native) {
                continue
            }
            $spxLarge = Convert-BenchNumber $spx.large_mibps
            $nativeLarge = Convert-BenchNumber $native.large_mibps
            $spxConcurrent = Convert-BenchNumber $spx.concurrent_mibps
            $nativeConcurrent = Convert-BenchNumber $native.concurrent_mibps
            $comparison = [pscustomobject]@{
                target = $target
                pool = $pool
                spx_protocol = $spx.selected_protocol
                native_protocol = $native.selected_protocol
                spx_large_mibps = $spxLarge
                native_large_mibps = $nativeLarge
                spx_concurrent_mibps = $spxConcurrent
                native_concurrent_mibps = $nativeConcurrent
                spx_large_speedup_over_native = if ($nativeLarge -gt 0) { [Math]::Round($spxLarge / $nativeLarge, 3) } else { $null }
                spx_concurrent_speedup_over_native = if ($nativeConcurrent -gt 0) { [Math]::Round($spxConcurrent / $nativeConcurrent, 3) } else { $null }
                ssh_direct_channel_open_latency_ms = $spx.last_ssh_direct_channel_open_latency_ms
                spx_peer_handshake_latency_ms = $spx.last_spx_peer_handshake_latency_ms
                spx_frame_write_batches = $spx.spx_frame_write_batches
                spx_frame_write_data_bytes = $spx.spx_frame_write_data_bytes
                spx_frame_write_vectored_writes = $spx.spx_frame_write_vectored_writes
                spx_frame_read_data_bytes = $spx.spx_frame_read_data_bytes
                spx_tcp_relay_duration_ms = $spx.last_spx_tcp_relay_duration_ms
                native_first_byte_latency_ms = $native.last_ssh_first_byte_latency_ms
                native_p95_first_byte_latency_ms = $native.p95_ssh_first_byte_latency_ms
                native_channel_queue_depth = $native.ssh_max_channel_queue_depth
                explanation = if ($spxConcurrent -gt $nativeConcurrent) {
                    "spx-over-ssh-direct won concurrent throughput at this pool; inspect SSH direct channel open latency, SPX frame counters, and relay duration for overhead attribution"
                } elseif ($nativeConcurrent -gt $spxConcurrent) {
                    "ssh-native won concurrent throughput at this pool; inspect native first-byte and queue-depth metrics for session scheduling behavior"
                } else {
                    "spx-over-ssh-direct and ssh-native concurrent throughput were tied or unavailable"
                }
            }
            $json = $comparison | ConvertTo-Json -Depth 6 -Compress
            $spx.ssh_vs_spx_overhead = $json
            $native.ssh_vs_spx_overhead = $json
            $comparisons.Add($comparison)
        }
    }
    return $comparisons
}

function Get-OpenSshControlMasterComparisons {
    param([object[]]$Rows)
    $comparisons = New-Object System.Collections.Generic.List[object]
    foreach ($group in ($Rows | Group-Object target)) {
        $target = [string]$group.Name
        $targetRows = @($group.Group)
        $baseline = @($targetRows | Where-Object { $_.case -eq "sshd-D" } | Select-Object -First 1)[0]
        if ($null -eq $baseline) {
            continue
        }
        $baselineValid = Test-BaselineRowValid -Row $baseline
        $bestNative = @($targetRows | Where-Object {
            $_.case -eq "ssh-native-direct" -and (Test-BaselineRowValid -Row $_)
        } | Sort-Object @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true } | Select-Object -First 1)[0]
        $bestSpx = @($targetRows | Where-Object {
            $_.case -eq "spx-ssh-direct" -and (Test-BaselineRowValid -Row $_)
        } | Sort-Object @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true } | Select-Object -First 1)[0]
        foreach ($cm in @($targetRows | Where-Object { $_.case -like "sshd-D-controlmaster*" })) {
            $cmValid = Test-BaselineRowValid -Row $cm
            $comparisonQuality = Get-BaselineComparisonQuality -Baseline $baseline -Candidate $cm
            $baselineLarge = Convert-BenchNumber $baseline.large_mibps
            $baselineConcurrent = Convert-BenchNumber $baseline.concurrent_mibps
            $cmLarge = Convert-BenchNumber $cm.large_mibps
            $cmConcurrent = Convert-BenchNumber $cm.concurrent_mibps
            $nativeLarge = if ($null -ne $bestNative) { Convert-BenchNumber $bestNative.large_mibps } else { 0.0 }
            $nativeConcurrent = if ($null -ne $bestNative) { Convert-BenchNumber $bestNative.concurrent_mibps } else { 0.0 }
            $spxLarge = if ($null -ne $bestSpx) { Convert-BenchNumber $bestSpx.large_mibps } else { 0.0 }
            $spxConcurrent = if ($null -ne $bestSpx) { Convert-BenchNumber $bestSpx.concurrent_mibps } else { 0.0 }
            $comparisons.Add([pscustomobject]@{
                target = $target
                case = $cm.case
                openssh_control_master_mode = $cm.openssh_control_master_mode
                openssh_control_master_reused = $cm.openssh_control_master_reused
                baseline_mode = $baseline.baseline_mode
                baseline_quality = $baseline.baseline_quality
                baseline_quality_reason = $baseline.baseline_quality_reason
                controlmaster_quality = $cm.baseline_quality
                controlmaster_quality_reason = $cm.baseline_quality_reason
                comparison_quality = $comparisonQuality
                baseline_large_mibps = if ($baselineValid -and $baselineLarge -gt 0) { $baselineLarge } else { $null }
                controlmaster_large_mibps = if ($cmValid -and $cmLarge -gt 0) { $cmLarge } else { $null }
                baseline_concurrent_mibps = if ($baselineValid -and $baselineConcurrent -gt 0) { $baselineConcurrent } else { $null }
                controlmaster_concurrent_mibps = if ($cmValid -and $cmConcurrent -gt 0) { $cmConcurrent } else { $null }
                best_ssh_native_pool = if ($null -ne $bestNative) { Get-BenchPoolSize $bestNative.transport_pool_size } else { $null }
                best_ssh_native_large_mibps = if ($nativeLarge -gt 0) { $nativeLarge } else { $null }
                best_ssh_native_concurrent_mibps = if ($nativeConcurrent -gt 0) { $nativeConcurrent } else { $null }
                best_spx_ssh_pool = if ($null -ne $bestSpx) { Get-BenchPoolSize $bestSpx.transport_pool_size } else { $null }
                best_spx_ssh_large_mibps = if ($spxLarge -gt 0) { $spxLarge } else { $null }
                best_spx_ssh_concurrent_mibps = if ($spxConcurrent -gt 0) { $spxConcurrent } else { $null }
                large_speedup = if ($baselineValid -and $cmValid -and $baselineLarge -gt 0 -and $cmLarge -gt 0) { [Math]::Round($cmLarge / $baselineLarge, 3) } else { $null }
                concurrent_speedup = if ($baselineValid -and $cmValid -and $baselineConcurrent -gt 0 -and $cmConcurrent -gt 0) { [Math]::Round($cmConcurrent / $baselineConcurrent, 3) } else { $null }
                controlmaster_vs_best_ssh_native_concurrent = if ($cmValid -and $nativeConcurrent -gt 0 -and $cmConcurrent -gt 0) { [Math]::Round($cmConcurrent / $nativeConcurrent, 3) } else { $null }
                controlmaster_vs_best_spx_ssh_concurrent = if ($cmValid -and $spxConcurrent -gt 0 -and $cmConcurrent -gt 0) { [Math]::Round($cmConcurrent / $spxConcurrent, 3) } else { $null }
                error = $cm.error
            })
        }
    }
    return $comparisons
}

function Get-TlsOverPlainRatios {
    param([object[]]$Rows)
    $comparisons = New-Object System.Collections.Generic.List[object]
    foreach ($group in ($Rows | Group-Object target)) {
        $target = [string]$group.Name
        $targetRows = @($group.Group)
        $poolSizes = @($targetRows | Where-Object {
            $_.case -in @("spx-plain-direct", "spx-tls-direct") -and
            $null -ne (Get-BenchPoolSize $_.transport_pool_size)
        } | ForEach-Object { Get-BenchPoolSize $_.transport_pool_size } | Sort-Object -Unique)
        foreach ($pool in $poolSizes) {
            $plain = @($targetRows | Where-Object {
                $_.case -eq "spx-plain-direct" -and (Get-BenchPoolSize $_.transport_pool_size) -eq $pool
            } | Select-Object -First 1)[0]
            $tls = @($targetRows | Where-Object {
                $_.case -eq "spx-tls-direct" -and (Get-BenchPoolSize $_.transport_pool_size) -eq $pool
            } | Select-Object -First 1)[0]
            if ($null -eq $plain -or $null -eq $tls) {
                continue
            }
            $plainLarge = Convert-BenchNumber $plain.large_mibps
            $tlsLarge = Convert-BenchNumber $tls.large_mibps
            $plainConcurrent = Convert-BenchNumber $plain.concurrent_mibps
            $tlsConcurrent = Convert-BenchNumber $tls.concurrent_mibps
            $comparison = [pscustomobject]@{
                target = $target
                pool = $pool
                plain_policy = $plain.direct_transport_policy
                tls_policy = $tls.direct_transport_policy
                plain_policy_reason = $plain.direct_transport_policy_reason
                tls_policy_reason = $tls.direct_transport_policy_reason
                tls_peer_auth_mode = $tls.tls_peer_auth_mode
                plain_large_mibps = $plainLarge
                tls_large_mibps = $tlsLarge
                tls_over_plain_large_ratio = if ($plainLarge -gt 0 -and $tlsLarge -gt 0) { [Math]::Round($tlsLarge / $plainLarge, 3) } else { $null }
                plain_concurrent_mibps = $plainConcurrent
                tls_concurrent_mibps = $tlsConcurrent
                tls_over_plain_concurrent_ratio = if ($plainConcurrent -gt 0 -and $tlsConcurrent -gt 0) { [Math]::Round($tlsConcurrent / $plainConcurrent, 3) } else { $null }
                plain_write_frames_per_batch = $plain.spx_write_frames_per_batch
                tls_write_frames_per_batch = $tls.spx_write_frames_per_batch
                plain_write_data_bytes_per_frame = $plain.spx_write_data_bytes_per_frame
                tls_write_data_bytes_per_frame = $tls.spx_write_data_bytes_per_frame
                plain_read_data_bytes_per_frame = $plain.spx_read_data_bytes_per_frame
                tls_read_data_bytes_per_frame = $tls.spx_read_data_bytes_per_frame
                plain_vectored_writes_per_frame = $plain.spx_vectored_writes_per_frame
                tls_vectored_writes_per_frame = $tls.spx_vectored_writes_per_frame
                plain_relay_remote_to_client_mibps = $plain.spx_relay_remote_to_client_mibps
                tls_relay_remote_to_client_mibps = $tls.spx_relay_remote_to_client_mibps
                plain_backpressure_timeouts = $plain.spx_tcp_stream_backpressure_timeouts
                tls_backpressure_timeouts = $tls.spx_tcp_stream_backpressure_timeouts
                explanation = if ($plainLarge -gt 0 -and $tlsLarge -gt 0 -and [Math]::Abs(1.0 - ($tlsLarge / $plainLarge)) -le 0.1) {
                    "TLS large-transfer throughput is within 10% of plain TCP; inspect SPX frame/copy counters before blaming TLS crypto"
                } elseif ($plainLarge -gt $tlsLarge) {
                    "Plain TCP is faster at this pool; compare frame batching and relay-copy counters to separate TLS cost from SPX overhead"
                } else {
                    "TLS/TCP matches or beats plain TCP at this pool while remaining the production direct policy"
                }
            }
            $comparisons.Add($comparison)
        }
    }
    return $comparisons
}

function Get-NativeQuicComparisons {
    param([object[]]$Rows)
    $comparisons = New-Object System.Collections.Generic.List[object]
    foreach ($targetGroup in ($Rows | Group-Object target)) {
        $target = $targetGroup.Name
        $framedRows = @($targetGroup.Group | Where-Object {
            $_.case -eq "spx-quic-direct" -and
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            [int]$_.large_exit -eq 0
        })
        $nativeRows = @($targetGroup.Group | Where-Object {
            $_.case -eq "quic-native-direct" -and
            [string]::IsNullOrWhiteSpace([string]$_.error) -and
            [int]$_.large_exit -eq 0
        })
        $allQuicPoolRows = @($framedRows) + @($nativeRows)
        $matchingPools = @($allQuicPoolRows | ForEach-Object { [int]$_.transport_pool_size } | Sort-Object -Unique)
        foreach ($pool in $matchingPools) {
            $framedPoolRows = @($framedRows | Where-Object { [int]$_.transport_pool_size -eq $pool })
            $nativePoolRows = @($nativeRows | Where-Object { [int]$_.transport_pool_size -eq $pool })
            if ($framedPoolRows.Count -eq 0 -or $nativePoolRows.Count -eq 0) {
                continue
            }
            $framed = $framedPoolRows[0]
            $native = $nativePoolRows[0]
            $comparisons.Add((New-NativeQuicComparison `
                -Target $target `
                -Scope "matching_pool" `
                -Framed $framed `
                -Native $native `
                -ReferenceFramedPool $framed))
        }
        $framedBest = @($framedRows | Sort-Object `
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true } |
            Select-Object -First 1)
        $framedPool8 = @($framedRows | Where-Object { [int]$_.transport_pool_size -eq 8 } | Select-Object -First 1)
        $nativeBest = @($nativeRows | Sort-Object `
            @{ Expression = { Convert-BenchNumber $_.large_mibps }; Descending = $true },
            @{ Expression = { Convert-BenchNumber $_.concurrent_mibps }; Descending = $true } |
            Select-Object -First 1)
        $nativePool8 = @($nativeRows | Where-Object { [int]$_.transport_pool_size -eq 8 } | Select-Object -First 1)
        if ($framedBest.Count -eq 0 -and $nativeBest.Count -eq 0) {
            continue
        }
        $framed = if ($framedBest.Count -gt 0) { $framedBest[0] } else { $null }
        $native = if ($nativeBest.Count -gt 0) { $nativeBest[0] } else { $null }
        $framed8 = if ($framedPool8.Count -gt 0) { $framedPool8[0] } else { $null }
        $native8 = if ($nativePool8.Count -gt 0) { $nativePool8[0] } else { $null }
        $comparisons.Add((New-NativeQuicComparison `
            -Target $target `
            -Scope "best_overall" `
            -Framed $framed `
            -Native $native `
            -ReferenceFramedPool $framed8 `
            -NativePoolSizes @($nativeRows | ForEach-Object { [int]$_.transport_pool_size } | Sort-Object -Unique)))
        if ($null -ne $framed8 -and $null -ne $native8) {
            $comparisons.Add((New-NativeQuicComparison `
                -Target $target `
                -Scope "pool8" `
                -Framed $framed8 `
                -Native $native8 `
                -ReferenceFramedPool $framed8))
        }
    }
    return $comparisons
}

function New-NativeQuicComparison {
    param(
        [string]$Target,
        [string]$Scope,
        $Framed,
        $Native,
        $ReferenceFramedPool = $null,
        [int[]]$NativePoolSizes = @()
    )
    $framedLarge = if ($null -ne $Framed) { Convert-BenchNumber $Framed.large_mibps } else { 0.0 }
    $nativeLarge = if ($null -ne $Native) { Convert-BenchNumber $Native.large_mibps } else { 0.0 }
    $framedConcurrent = if ($null -ne $Framed) { Convert-BenchNumber $Framed.concurrent_mibps } else { 0.0 }
    $nativeConcurrent = if ($null -ne $Native) { Convert-BenchNumber $Native.concurrent_mibps } else { 0.0 }
    $referenceLarge = if ($null -ne $ReferenceFramedPool) { Convert-BenchNumber $ReferenceFramedPool.large_mibps } else { 0.0 }
    $referenceConcurrent = if ($null -ne $ReferenceFramedPool) { Convert-BenchNumber $ReferenceFramedPool.concurrent_mibps } else { 0.0 }
    $largeSpeedup = if ($framedLarge -gt 0 -and $nativeLarge -gt 0) { [Math]::Round($nativeLarge / $framedLarge, 3) } else { $null }
    $concurrentSpeedup = if ($framedConcurrent -gt 0 -and $nativeConcurrent -gt 0) { [Math]::Round($nativeConcurrent / $framedConcurrent, 3) } else { $null }
    $suspects = Get-NativeQuicBottleneckSuspects -Native $Native -Framed $Framed -LargeSpeedup $largeSpeedup -ConcurrentSpeedup $concurrentSpeedup
    [pscustomobject]@{
        target = $Target
        comparison_scope = $Scope
        pool = if ($null -ne $Framed) { [int]$Framed.transport_pool_size } elseif ($null -ne $Native) { [int]$Native.transport_pool_size } else { $null }
        framed_pool_size = if ($null -ne $Framed) { [int]$Framed.transport_pool_size } else { $null }
        framed_large_mibps = $framedLarge
        framed_concurrent_mibps = $framedConcurrent
        reference_framed_pool_size = if ($null -ne $ReferenceFramedPool) { [int]$ReferenceFramedPool.transport_pool_size } else { $null }
        reference_framed_large_mibps = $referenceLarge
        reference_framed_concurrent_mibps = $referenceConcurrent
        native_pool_sizes_tested = if ($NativePoolSizes.Count -gt 0) { $NativePoolSizes -join "," } else { $null }
        native_pool_size = if ($null -ne $Native) { [int]$Native.transport_pool_size } else { $null }
        native_large_mibps = $nativeLarge
        native_concurrent_mibps = $nativeConcurrent
        native_first_byte_samples = if ($null -ne $Native) { $Native.quic_flow_first_byte_samples } else { $null }
        native_max_first_byte_latency_ms = if ($null -ne $Native) { $Native.max_quic_flow_first_byte_latency_ms } else { $null }
        native_stream_open_failures = if ($null -ne $Native) { $Native.quic_stream_open_failures } else { $null }
        native_header_write_failures = if ($null -ne $Native) { $Native.quic_header_write_failures } else { $null }
        native_copy_failures = if ($null -ne $Native) { $Native.quic_copy_failures } else { $null }
        native_backpressure_timeouts = if ($null -ne $Native) { $Native.quic_backpressure_timeouts } else { $null }
        native_max_copy_duration_ms = if ($null -ne $Native) { $Native.max_quic_copy_duration_ms } else { $null }
        native_resets = if ($null -ne $Native) { $Native.quic_flow_resets } else { $null }
        native_control_degraded = if ($null -ne $Native) { $Native.control_degraded } else { $null }
        native_control_state = if ($null -ne $Native) { $Native.control_state } else { $null }
        native_connection_pool_size = if ($null -ne $Native) { $Native.quic_connection_pool_size } else { $null }
        native_connection_pool_policy = if ($null -ne $Native) { $Native.quic_connection_pool_policy } else { $null }
        native_connection_pool_workload_hint = if ($null -ne $Native) { $Native.quic_connection_pool_workload_hint } else { $null }
        native_connection_pool_reason = if ($null -ne $Native) { $Native.quic_connection_pool_reason } else { $null }
        native_connection_pool_mode = if ($null -ne $Native) { $Native.quic_connection_pool_mode } else { $null }
        native_connection_pool_selection_policy = if ($null -ne $Native) { $Native.quic_connection_pool_selection_policy } else { $null }
        native_active_quic_connections = if ($null -ne $Native) { $Native.active_quic_connections } else { $null }
        native_connection_opened_flows = if ($null -ne $Native) { $Native.quic_connection_opened_flows } else { $null }
        native_connection_control_states = if ($null -ne $Native) { $Native.quic_connection_control_states } else { $null }
        native_connection_control_degraded = if ($null -ne $Native) { $Native.quic_connection_control_degraded } else { $null }
        framed_control_degraded = if ($null -ne $Framed) { $Framed.control_degraded } else { $null }
        framed_control_state = if ($null -ne $Framed) { $Framed.control_state } else { $null }
        framed_resets = if ($null -ne $Framed) { $Framed.quic_flow_resets } else { $null }
        framed_max_copy_duration_ms = if ($null -ne $Framed) { $Framed.max_quic_copy_duration_ms } else { $null }
        native_quic_udp_runtime = if ($null -ne $Native) { $Native.quic_udp_runtime } else { $null }
        native_quic_udp_gso = if ($null -ne $Native) { $Native.quic_udp_gso } else { $null }
        native_quic_packetization = if ($null -ne $Native) { $Native.quic_packetization } else { $null }
        large_speedup = $largeSpeedup
        concurrent_speedup = $concurrentSpeedup
        closes_gap_with_reference_large = if ($referenceLarge -gt 0 -and $nativeLarge -gt 0) { [Math]::Round($nativeLarge / $referenceLarge, 3) } else { $null }
        closes_gap_with_reference_concurrent = if ($referenceConcurrent -gt 0 -and $nativeConcurrent -gt 0) { [Math]::Round($nativeConcurrent / $referenceConcurrent, 3) } else { $null }
        bottleneck_suspects = $suspects
        explanation = Get-NativeQuicComparisonExplanation -Suspects $suspects -LargeSpeedup $largeSpeedup -ConcurrentSpeedup $concurrentSpeedup
    }
}

function Get-NativeQuicBottleneckSuspects {
    param($Native, $Framed, $LargeSpeedup, $ConcurrentSpeedup)
    $suspects = New-Object System.Collections.Generic.List[string]
    if ($null -eq $Native -or $null -eq $Framed) {
        $suspects.Add("missing_matching_result")
        return $suspects.ToArray()
    }
    $nativeConnections = Convert-BenchInt $Native.active_quic_connections 0
    $framedPool = Convert-BenchInt $Framed.transport_pool_size 0
    if ($framedPool -gt 0 -and $nativeConnections -gt 0 -and $nativeConnections -lt $framedPool) {
        $suspects.Add("connection_count")
    }
    if ((Convert-BenchInt $Native.quic_stream_open_failures 0) -gt 0 -or (Convert-BenchInt $Native.quic_header_write_failures 0) -gt 0) {
        $suspects.Add("stream_lifecycle")
    }
    if ((Convert-BenchInt $Native.quic_flow_resets 0) -gt 0 -or (Convert-BenchInt $Native.quic_copy_failures 0) -gt 0 -or (Convert-BenchInt $Native.quic_backpressure_timeouts 0) -gt 0) {
        $suspects.Add("data_copy")
    }
    if ([string]::IsNullOrWhiteSpace([string]$Native.quic_udp_gso) -or [string]::IsNullOrWhiteSpace([string]$Native.quic_packetization)) {
        $suspects.Add("udp_path")
    }
    if ([string]$Native.control_degraded -eq "True" -or [string]$Native.control_degraded -eq "true" -or [string]$Native.quic_connection_control_degraded -match "true") {
        $suspects.Add("control_degradation")
    }
    if (($null -ne $LargeSpeedup -and $LargeSpeedup -lt 1.0) -or ($null -ne $ConcurrentSpeedup -and $ConcurrentSpeedup -lt 1.0)) {
        if ($suspects.Count -eq 0) {
            $suspects.Add("unexplained_native_slowdown")
        }
    }
    if ($suspects.Count -eq 0) {
        $suspects.Add("native_not_slower_or_inconclusive")
    }
    return $suspects.ToArray()
}

function Get-NativeQuicComparisonExplanation {
    param($Suspects, $LargeSpeedup, $ConcurrentSpeedup)
    $speed = "large_speedup=$LargeSpeedup concurrent_speedup=$ConcurrentSpeedup"
    if ($Suspects -contains "connection_count") {
        return "$speed; native active connection count is lower than the framed pool for this comparison"
    }
    if ($Suspects -contains "stream_lifecycle") {
        return "$speed; stream-open or header-write failures point at native stream lifecycle overhead"
    }
    if ($Suspects -contains "data_copy") {
        return "$speed; reset/copy/backpressure counters point at native data-copy behavior"
    }
    if ($Suspects -contains "udp_path") {
        return "$speed; UDP/GSO/packetization diagnostics are incomplete, so the UDP path remains a suspect"
    }
    if ($Suspects -contains "control_degradation") {
        return "$speed; control health degraded during the native run"
    }
    return "$speed; no single native bottleneck was proven by available counters"
}

function Get-QuicProfileSummaries {
    param([object[]]$Rows)
    $summaries = New-Object System.Collections.Generic.List[object]
    foreach ($row in @($Rows | Where-Object { $_.quic_profile_enabled -eq $true })) {
        $suspects = New-Object System.Collections.Generic.List[string]
        if (-not [string]::IsNullOrWhiteSpace([string]$row.error_kind) -or -not [string]::IsNullOrWhiteSpace([string]$row.error)) {
            $suspects.Add("startup_or_connect_failure")
        }
        if ([string]::IsNullOrWhiteSpace([string]$row.quic_profile_packet_loss)) {
            $suspects.Add("packet_loss_unknown")
        }
        if ([string]::IsNullOrWhiteSpace([string]$row.quic_profile_max_datagram_size)) {
            $suspects.Add("packetization_unknown")
        }
        if ((Convert-BenchInt $row.quic_stream_open_failures 0) -gt 0 -or (Convert-BenchInt $row.quic_header_write_failures 0) -gt 0) {
            $suspects.Add("stream_lifecycle")
        }
        if ((Convert-BenchInt $row.quic_copy_failures 0) -gt 0 -or (Convert-BenchInt $row.quic_flow_resets 0) -gt 0) {
            $suspects.Add("copy_or_reset")
        }
        if ((Convert-BenchInt $row.quic_backpressure_timeouts 0) -gt 0) {
            $suspects.Add("backpressure_timeout")
        }
        if ([string]$row.control_degraded -eq "True" -or [string]$row.control_degraded -eq "true") {
            $suspects.Add("control_degraded")
        }
        $largeMibps = Convert-BenchNumber $row.large_mibps
        if ($largeMibps -gt 0 -and $largeMibps -lt 5.0) {
            $suspects.Add("low_single_connection_throughput")
        }
        if ((Convert-BenchNumber $row.quic_profile_process_total_cpu_delta_ms) -gt 0 -and (Convert-BenchNumber $row.large_seconds) -gt 0) {
            $cpuRatio = [Math]::Round((Convert-BenchNumber $row.quic_profile_process_total_cpu_delta_ms) / ((Convert-BenchNumber $row.large_seconds) * 1000.0), 3)
        } else {
            $cpuRatio = $null
        }
        $summaries.Add([pscustomobject]@{
            target = $row.target
            case = $row.case
            pool = $row.transport_pool_size
            large_mibps = $row.large_mibps
            concurrent_mibps = $row.concurrent_mibps
            quic_max_bidi_streams = $row.quic_max_bidi_streams
            quic_stream_receive_window = $row.quic_stream_receive_window
            quic_receive_window = $row.quic_receive_window
            quic_keep_alive_interval_secs = $row.quic_keep_alive_interval_secs
            quic_idle_timeout_secs = $row.quic_idle_timeout_secs
            quic_copy_buffer_size = $row.quic_copy_buffer_size
            quic_stream_open_timeout_secs = $row.quic_stream_open_timeout_secs
            quic_backpressure_timeout_secs = $row.quic_backpressure_timeout_secs
            quic_backpressure_timeouts = $row.quic_backpressure_timeouts
            quic_udp_runtime = $row.quic_udp_runtime
            quic_udp_gso = $row.quic_udp_gso
            quic_udp_gso_source = $row.quic_udp_gso_source
            quic_packetization = $row.quic_packetization
            quic_profile_next_bottleneck = $row.quic_profile_next_bottleneck
            packet_loss_source = $row.quic_profile_packet_loss_source
            max_datagram_size_source = $row.quic_profile_max_datagram_size_source
            process_cpu_delta_ms = $row.quic_profile_process_total_cpu_delta_ms
            process_cpu_ratio_to_large_wall = $cpuRatio
            process_peak_working_set_bytes = $row.quic_profile_process_peak_working_set_bytes
            bottleneck_suspects = if ($suspects.Count -gt 0) { $suspects.ToArray() } else { @("inconclusive") }
        })
    }
    return $summaries
}

function Get-QuicProfileRecommendations {
    param([object[]]$Rows)
    $profiles = @($Rows | Where-Object { $_.quic_profile_enabled -eq $true -and (Test-QuicBenchmarkCase -Case $_.case) -and $null -ne $_.large_mibps -and $null -ne $_.concurrent_mibps })
    if ($profiles.Count -eq 0) {
        return $null
    }
    $recommendationFor = {
        param([string]$Workload)
        $ranked = @(
            $profiles | Sort-Object @{
                Expression = {
                    $large = Convert-BenchNumber $_.large_mibps
                    $concurrent = Convert-BenchNumber $_.concurrent_mibps
                    switch ($Workload) {
                        "large_flow" { $large }
                        "high_concurrency" { $concurrent }
                        default {
                            if ($large -gt 0 -and $concurrent -gt 0) {
                                [Math]::Round(($large + $concurrent) / 2.0, 3)
                            } else {
                                0.0
                            }
                        }
                    }
                }
                Descending = $true
            },
            @{
                Expression = { Convert-BenchNumber $_.quic_backpressure_timeouts 0 }
                Descending = $false
            },
            @{
                Expression = { if ([string]::IsNullOrWhiteSpace([string]$_.control_degraded) -or [string]$_.control_degraded -eq "False" -or [string]$_.control_degraded -eq "false") { 0 } else { 1 } }
                Descending = $false
            }
        | Select-Object -First 1)
        if ($ranked.Count -eq 0) {
            return $null
        }
        $row = $ranked[0]
        [pscustomobject]@{
            workload = $Workload
            target = $row.target
            case = $row.case
            selected_protocol = $row.selected_protocol
            pool = $row.transport_pool_size
            large_mibps = $row.large_mibps
            concurrent_mibps = $row.concurrent_mibps
            control_health = $row.link_control_health
            failure_kind = if ([string]::IsNullOrWhiteSpace([string]$row.error_kind)) { $null } else { $row.error_kind }
            parameter_set = [pscustomobject]@{
                max_bidi_streams = $row.quic_max_bidi_streams
                stream_receive_window = $row.quic_stream_receive_window
                receive_window = $row.quic_receive_window
                keep_alive_interval_secs = $row.quic_keep_alive_interval_secs
                idle_timeout_secs = $row.quic_idle_timeout_secs
            }
            next_bottleneck = $row.quic_profile_next_bottleneck
            reason = switch ($Workload) {
                "large_flow" { "picked the profiled QUIC row with the highest large-transfer throughput while preferring healthy control and fewer backpressure signals" }
                "high_concurrency" { "picked the profiled QUIC row with the highest concurrent throughput while preferring healthy control and fewer backpressure signals" }
                default { "picked the profiled QUIC row with the best balanced large and concurrent throughput while preferring healthy control and fewer backpressure signals" }
            }
        }
    }
    [pscustomobject]@{
        large_flow = & $recommendationFor "large_flow"
        high_concurrency = & $recommendationFor "high_concurrency"
        mixed = & $recommendationFor "mixed"
    }
}

function Get-QuicProfileSweepPlan {
    [pscustomobject]@{
        target = "direct-peer"
        scope = "single-connection QUIC throughput"
        pool_size = 1
        max_bidi_streams = @($QuicMaxBidiStreams, [Math]::Min($QuicMaxBidiStreams * 2, 4096)) | Sort-Object -Unique
        stream_receive_window = @($QuicStreamReceiveWindow, [Math]::Min($QuicStreamReceiveWindow * 2, 67108864), [Math]::Min($QuicStreamReceiveWindow * 4, 67108864)) | Sort-Object -Unique
        receive_window = @($QuicReceiveWindow, [Math]::Min($QuicReceiveWindow * 2, 268435456), [Math]::Min($QuicReceiveWindow * 4, 268435456)) | Sort-Object -Unique
        keep_alive_interval_secs = @($QuicKeepAliveIntervalSecs, 5, 10, 20) | Sort-Object -Unique
        idle_timeout_secs = @($QuicIdleTimeoutSecs, 60, 120) | Sort-Object -Unique
        command_hint = "Run with -QuicProfile -Targets <direct-peer> -TransportPoolSizes 1 and vary the listed --quic-* values to isolate window, UDP, and copy bottlenecks."
    }
}
