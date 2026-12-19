// Stats Calculation Worker
// Runs in a separate thread to avoid blocking the main stream

let lastStats = {
    bytesReceived: 0,
    bytesSent: 0,
    timestamp: 0,
    framesDecoded: 0,
    framesEncoded: 0,
    audioBytesReceived: 0,
    audioBytesSent: 0,
    // Ping stats
    rttSum: 0,
    rttCount: 0
};

self.onmessage = function (e) {
    const { type, data } = e.data;

    if (type === 'reset') {
        lastStats = {
            bytesReceived: 0,
            bytesSent: 0,
            timestamp: 0,
            framesDecoded: 0,
            framesEncoded: 0,
            audioBytesReceived: 0,
            audioBytesSent: 0,
            rttSum: 0,
            rttCount: 0
        };
        return;
    }

    if (type === 'process') {
        const result = processStats(data.reports, data.isHost);
        self.postMessage({ type: 'stats_result', data: result });
    }
};

function processStats(reports, isHost) {
    let videoInbound = null;
    let audioInbound = null;
    let videoOutbound = null;
    let audioOutbound = null;
    let remoteInbound = null; // For host to check packet loss seen by receiver
    let candidatePair = null;
    let videoCodec = null;
    let audioCodec = null;

    // Parse reports
    for (const report of reports) {
        if (report.type === 'inbound-rtp' && report.kind === 'video') {
            videoInbound = report;
        }
        if (report.type === 'inbound-rtp' && report.kind === 'audio') {
            audioInbound = report;
        }
        if (report.type === 'outbound-rtp' && report.kind === 'video') {
            videoOutbound = report;
        }
        if (report.type === 'outbound-rtp' && report.kind === 'audio') {
            audioOutbound = report;
        }
        if (report.type === 'remote-inbound-rtp' && report.kind === 'video') {
            remoteInbound = report;
        }
        if (report.type === 'candidate-pair' && report.state === 'succeeded') {
            candidatePair = report;
        }
        if (report.type === 'codec' && report.mimeType?.includes('video')) {
            videoCodec = report;
        }
        if (report.type === 'codec' && report.mimeType?.includes('audio')) {
            audioCodec = report;
        }
    }

    const now = Date.now();

    // Initialize baseline if first tick
    if (lastStats.timestamp === 0) {
        lastStats.timestamp = now;
        if (videoInbound) {
            lastStats.bytesReceived = videoInbound.bytesReceived || 0;
            lastStats.framesDecoded = videoInbound.framesDecoded || 0;
        }
        if (audioInbound) {
            lastStats.audioBytesReceived = audioInbound.bytesReceived || 0;
        }
        if (videoOutbound) {
            lastStats.bytesSent = videoOutbound.bytesSent || 0;
            lastStats.framesEncoded = videoOutbound.framesEncoded || 0;
        }
        if (audioOutbound) {
            lastStats.audioBytesSent = audioOutbound.bytesSent || 0;
        }
        return null; // Skip first tick
    }

    const timeDiff = (now - lastStats.timestamp) / 1000;

    if (timeDiff <= 0) {
        return null;
    }

    let result = {
        fps: 0,
        fpsClass: 'bad',
        videoBitrate: 0,
        videoBitrateFormatted: '--',
        videoBitrateClass: 'bad',
        audioBitrate: 0,
        audioBitrateFormatted: '--',
        resolution: '--',
        ping: '--',
        packetLoss: '--',
        packetLossClass: 'good',
        qualityScore: 0
    };

    // Calculate Ping (RTT)
    if (candidatePair && candidatePair.currentRoundTripTime !== undefined) {
        const rttMs = Math.round(candidatePair.currentRoundTripTime * 1000);

        lastStats.rttSum += rttMs;
        lastStats.rttCount++;
        const rttAvg = Math.round(lastStats.rttSum / lastStats.rttCount);

        result.ping = `${rttMs} / ${rttAvg} ms`;
    }

    if (isHost && videoOutbound) {
        // Host: use outbound stats
        const framesEncoded = videoOutbound.framesEncoded || 0;
        const framesDiff = framesEncoded - (lastStats.framesEncoded || 0);
        result.fps = timeDiff > 0 ? Math.round(framesDiff / timeDiff) : 0;
        result.fpsClass = getFpsClass(result.fps);

        const bytesSent = videoOutbound.bytesSent || 0;
        const bytesDiff = bytesSent - lastStats.bytesSent;
        result.videoBitrate = timeDiff > 0 ? Math.round((bytesDiff * 8) / timeDiff / 1000) : 0;
        result.videoBitrateFormatted = formatBitrate(result.videoBitrate);
        result.videoBitrateClass = getBitrateClass(result.videoBitrate);

        if (audioOutbound) {
            const audioBytesSent = audioOutbound.bytesSent || 0;
            const audioBytesDiff = audioBytesSent - (lastStats.audioBytesSent || 0);
            result.audioBitrate = timeDiff > 0 ? Math.round((audioBytesDiff * 8) / timeDiff / 1000) : 0;
            result.audioBitrateFormatted = formatBitrate(result.audioBitrate);
            lastStats.audioBytesSent = audioBytesSent;
        }

        result.resolution = (videoOutbound.frameWidth && videoOutbound.frameHeight)
            ? `${videoOutbound.frameWidth}×${videoOutbound.frameHeight}`
            : '--';

        // Outbound packet loss (seen by receiver)
        let lossRate = 0;
        if (remoteInbound) {
            // Fraction lost is usually 0..1
            lossRate = (remoteInbound.fractionLost || 0) * 100;
            result.packetLoss = lossRate.toFixed(2) + '%';
            result.packetLossClass = getPacketLossClass(lossRate);
        } else {
            result.packetLoss = '0.00%';
        }

        // Quality score for host
        result.qualityScore = calculateQualityScore(result.fps, result.videoBitrate, lossRate, videoOutbound.frameHeight || 0);

        lastStats.bytesSent = bytesSent;
        lastStats.framesEncoded = framesEncoded;

    } else if (!isHost && videoInbound) {
        // Viewer: use inbound stats
        const framesDecoded = videoInbound.framesDecoded || 0;
        const framesDiff = framesDecoded - lastStats.framesDecoded;
        result.fps = timeDiff > 0 ? Math.round(framesDiff / timeDiff) : 0;
        result.fpsClass = getFpsClass(result.fps);

        const bytesReceived = videoInbound.bytesReceived || 0;
        const bytesDiff = bytesReceived - lastStats.bytesReceived;
        result.videoBitrate = timeDiff > 0 ? Math.round((bytesDiff * 8) / timeDiff / 1000) : 0;
        result.videoBitrateFormatted = formatBitrate(result.videoBitrate);
        result.videoBitrateClass = getBitrateClass(result.videoBitrate);

        if (audioInbound) {
            const audioBytesReceived = audioInbound.bytesReceived || 0;
            const audioBytesDiff = audioBytesReceived - (lastStats.audioBytesReceived || 0);
            result.audioBitrate = timeDiff > 0 ? Math.round((audioBytesDiff * 8) / timeDiff / 1000) : 0;
            result.audioBitrateFormatted = formatBitrate(result.audioBitrate);
            lastStats.audioBytesReceived = audioBytesReceived;
        }

        result.resolution = (videoInbound.frameWidth && videoInbound.frameHeight)
            ? `${videoInbound.frameWidth}×${videoInbound.frameHeight}`
            : '--';

        const packetsLost = videoInbound.packetsLost || 0;
        const packetsReceived = videoInbound.packetsReceived || 0;
        const lossRate = packetsReceived > 0 ? ((packetsLost / (packetsLost + packetsReceived)) * 100) : 0;
        result.packetLoss = lossRate.toFixed(2) + '%';
        result.packetLossClass = getPacketLossClass(lossRate);

        result.qualityScore = calculateQualityScore(result.fps, result.videoBitrate, lossRate, videoInbound.frameHeight || 0);

        lastStats.bytesReceived = bytesReceived;
        lastStats.framesDecoded = framesDecoded;
    }

    lastStats.timestamp = now;

    return result;
}

function formatBitrate(kbps) {
    if (kbps >= 1000) {
        return (kbps / 1000).toFixed(1) + ' Mbps';
    }
    return kbps + ' kbps';
}

function getFpsClass(fps) {
    if (fps >= 55) return 'good';
    if (fps >= 25) return 'warning';
    return 'bad';
}

function getBitrateClass(kbps) {
    if (kbps >= 5000) return 'good';
    if (kbps >= 2000) return 'warning';
    return 'bad';
}

function getPacketLossClass(lossPercent) {
    if (lossPercent < 0.5) return 'good';
    if (lossPercent < 2) return 'warning';
    return 'bad';
}

function calculateQualityScore(fps, bitrateKbps, packetLoss, height) {
    let score = 0;

    // FPS contribution (0-30 points)
    const fpsScore = Math.min(fps / 60, 1) * 30;
    score += fpsScore;

    // Bitrate contribution (0-30 points)
    const targetBitrate = height >= 1080 ? 8000 : (height >= 720 ? 4000 : 2000);
    const bitrateScore = Math.min(bitrateKbps / targetBitrate, 1) * 30;
    score += bitrateScore;

    // Resolution contribution (0-25 points)
    if (height >= 1080) score += 25;
    else if (height >= 720) score += 18;
    else if (height >= 480) score += 10;
    else score += 5;

    // Packet loss penalty (0-15 points deduction)
    const lossDeduction = Math.min(packetLoss * 3, 15);
    score -= lossDeduction;

    return Math.max(0, Math.min(100, Math.round(score)));
}

// End of stats worker - duplicate code removed
