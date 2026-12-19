// =============================================================================
// STREAM METRICS MODULE — Stats collection, worker delegation, and display
// =============================================================================
(() => {
    // --- DOM Elements ---
    const metricFps = document.getElementById('metricFps');
    const metricVideoBitrate = document.getElementById('metricVideoBitrate');
    const metricAudioBitrate = document.getElementById('metricAudioBitrate');
    const metricResolution = document.getElementById('metricResolution');
    const metricPing = document.getElementById('metricPing');
    const metricPacketLoss = document.getElementById('metricPacketLoss');
    const qualityBar = document.getElementById('qualityBar');

    // --- State ---
    let metricsInterval = null;
    let metricsArmed = false;   // true when a stream is active and metrics *should* run
    let isStatsTabActive = false; // true when the Stats tab pane is visible
    let lastStats = { bytesReceived: 0, bytesSent: 0, timestamp: 0, framesDecoded: 0, framesReceived: 0 };

    // --- Stats Web Worker ---
    let statsWorker = null;
    try {
        statsWorker = new Worker('stats-worker.js');
        statsWorker.onmessage = handleStatsWorkerMessage;
        statsWorker.onerror = (e) => console.error('Stats worker error:', e);
    } catch (e) {
        console.warn('Web Worker not supported, using main thread for stats');
    }

    // --- Public API (exposed on window) ---

    // Arms metrics collection; the interval only runs while the Stats tab is visible.
    window._startMetricsCollection = function () {
        metricsArmed = true;
        console.log("Metrics armed — will collect while Stats tab is open.");

        // Reset worker state
        if (statsWorker) {
            statsWorker.postMessage({ type: 'reset' });
        }

        // Only start the interval right away if the stats tab is already open
        if (isStatsTabActive) {
            startMetricsInterval();
        }
    };

    // Fully stops and disarms metrics collection.
    window._stopMetricsCollection = function () {
        metricsArmed = false;
        if (metricsInterval) {
            clearInterval(metricsInterval);
            metricsInterval = null;
        }
        resetMetricsDisplay();
    };

    // Called by the tab-switching handler in app.js.
    window._setStatsTabActive = function (active) {
        isStatsTabActive = active;

        if (active && metricsArmed && !metricsInterval) {
            startMetricsInterval();
        } else if (!active && metricsInterval) {
            pauseMetricsInterval();
        }
    };

    // --- Interval Control ---

    // Actually starts the 1-second polling interval.
    function startMetricsInterval() {
        if (metricsInterval) clearInterval(metricsInterval);
        console.log("Stats interval started.");

        metricsInterval = setInterval(async () => {
            // Get the first active peer connection for metrics
            const activePeerConnection = peerConnections.values().next().value;
            if (!activePeerConnection) return;

            try {
                const stats = await activePeerConnection.getStats();

                // Convert stats to array for worker
                const reports = [];
                stats.forEach(report => {
                    reports.push({
                        type: report.type,
                        kind: report.kind,
                        bytesReceived: report.bytesReceived,
                        bytesSent: report.bytesSent,
                        framesDecoded: report.framesDecoded,
                        framesEncoded: report.framesEncoded,
                        frameWidth: report.frameWidth,
                        frameHeight: report.frameHeight,
                        packetsLost: report.packetsLost,
                        packetsReceived: report.packetsReceived,
                        qualityLimitationReason: report.qualityLimitationReason,
                        mimeType: report.mimeType,
                        state: report.state,
                        // Additional fields for advanced metrics
                        fractionLost: report.fractionLost,
                        currentRoundTripTime: report.currentRoundTripTime
                    });
                });

                // Use worker if available, else process on main thread
                if (statsWorker) {
                    statsWorker.postMessage({
                        type: 'process',
                        data: { reports, isHost }
                    });
                } else {
                    // Fallback to main thread processing
                    processStatsMainThread(reports);
                }
            } catch (e) {
                console.warn('Stats collection error:', e);
            }
        }, 1000); // Update every second
    }

    // Pauses the interval without disarming (so switching back to Stats tab resumes it).
    function pauseMetricsInterval() {
        if (metricsInterval) {
            clearInterval(metricsInterval);
            metricsInterval = null;
            console.log("Stats interval paused.");
        }
    }

    // --- Worker Message Handler ---
    function handleStatsWorkerMessage(e) {
        const { type, data } = e.data;
        if (type === 'stats_result' && data) {
            updateMetricsDisplay(data);

            // Log performance issues
            if (data.fps < 15 && data.fps > 0) {
                console.warn(`STREAM_ISSUE: Low FPS detected (${data.fps} fps)`);
            }
            if (data.packetLossClass === 'bad') {
                console.error(`STREAM_ISSUE: High Packet Loss detected (${data.packetLoss})`);
            }
        }
    }

    // --- Display ---
    function updateMetricsDisplay(stats) {
        metricFps.textContent = stats.fps + ' fps';
        metricFps.className = 'metric-value ' + stats.fpsClass;

        metricVideoBitrate.textContent = stats.videoBitrateFormatted;
        metricVideoBitrate.className = 'metric-value ' + stats.videoBitrateClass;

        metricAudioBitrate.textContent = stats.audioBitrateFormatted;

        metricResolution.textContent = stats.resolution;
        metricPing.textContent = stats.ping;

        metricPacketLoss.textContent = stats.packetLoss;
        metricPacketLoss.className = 'metric-value ' + stats.packetLossClass;

        qualityBar.style.width = stats.qualityScore + '%';
    }

    // Fallback main thread processing (simplified)
    function processStatsMainThread(reports) {
        let videoReport = null;
        for (const r of reports) {
            if ((r.type === 'inbound-rtp' || r.type === 'outbound-rtp') && r.kind === 'video') {
                videoReport = r;
                break;
            }
        }
        if (videoReport) {
            const res = videoReport.frameWidth && videoReport.frameHeight
                ? `${videoReport.frameWidth}×${videoReport.frameHeight}` : '--';
            metricResolution.textContent = res;
        }
    }

    function resetMetricsDisplay() {
        metricFps.textContent = '--';
        metricFps.className = 'metric-value';
        metricVideoBitrate.textContent = '--';
        metricVideoBitrate.className = 'metric-value';
        metricAudioBitrate.textContent = '--';
        metricAudioBitrate.className = 'metric-value';
        metricResolution.textContent = '--';
        metricPing.textContent = '--';
        metricPacketLoss.textContent = '--';
        metricPacketLoss.className = 'metric-value';
        qualityBar.style.width = '0%';
        lastStats = { bytesReceived: 0, bytesSent: 0, timestamp: 0, framesDecoded: 0, framesReceived: 0 };
    }
})();
