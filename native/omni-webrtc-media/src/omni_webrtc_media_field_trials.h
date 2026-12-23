#pragma once

// The acknowledged rate includes RTX and RTP overhead. Leave room for both
// when sustained loss calls for a lower estimate. The loss model and its
// upper bound still decide when to back off.
// RTX limiter detached at 85a228f95fc2 by default. Enabling it on 2026-12-04 did not help on busy policer2 (worst drop 27.3% vs 14.9%, three runs each).
// Every probe lasts 100 ms, as upstream's own repeated initial probes do, not the default 15 ms: a
// tunnel (TUN) hands packets over in bunches, and 15 ms of packets then arrive at once. Measured on
// the live path without Omni (2026-12-20): 70 % of 15 ms probes are refused as arriving more than
// twice as fast as they were sent, 48 % of 50 ms ones, 17 % of 100 ms ones
// (docs/bugs/call-rate-crept-on-a-bunching-path.md).
//
// ProbingBehavior: the first packet this large starts a waiting probe. Upstream's 200 bytes tells sound
// from video; a sound packet that carries a copy of the one before reaches 277, and the start probes
// ran on sound alone, before there was video to fill them.
inline constexpr char kOmniFieldTrials[] =
    "WebRTC-RFC8888CongestionControlFeedback/Enabled/"
    "WebRTC-SendNackDelayMs/10/"
    "WebRTC-Bwe-LossBasedBweV2/LowerBoundByAckedRateFactor:0.85/"
    "WebRTC-Bwe-ProbingConfiguration/min_probe_duration:100ms,min_probe_delta:20ms/"
    "WebRTC-Bwe-ProbingBehavior/min_packet_size:400/"
    "WebRTC-AddPacingToCongestionWindowPushback/Enabled/";
