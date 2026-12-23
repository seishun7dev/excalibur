/*
 * Copyright 2025 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#include "livekit/apm.h"

#include "api/audio/builtin_audio_processing_builder.h"
#include "api/environment/environment_factory.h"

#include <iostream>
#include <memory>

namespace livekit_ffi {

AudioProcessingModule::AudioProcessingModule(
    const AudioProcessingConfig& config) {
  // streamer: the friends, the film and its copy from the capture reach the microphone at different
  // times (voice.rs). The filter sets its time by one of them: with the engine's own 2 ms of room
  // before it, a sound that comes earlier stayed in (measured: 0 dB less; with these, 43 dB or more).
  auto echo = webrtc::EchoCanceller3Config::CreateDefaultMultichannelConfig();
  echo.delay.delay_headroom_samples = 320;  // 20 ms
  echo.filter.refined.length_blocks = echo.filter.coarse.length_blocks = 20;  // 80 ms
  echo.filter.refined_initial.length_blocks =
      echo.filter.coarse_initial.length_blocks = 20;
  // The engine's own settings are for a poor copy of the echo: they turned down our voice with the
  // film (measured, film as loud as the voice: 39 % of the speech lost; with these 22 %). We have
  // an exact copy, so more of the echo is taken out without touching the voice (erle), and the
  // voice counts as heard as soon as it is as loud as the echo that is left.
  echo.erle.max_l = 30;
  echo.erle.max_h = 10;
  auto& voice = echo.suppressor.dominant_nearend_detection;
  voice.enr_threshold = 1;
  voice.use_during_initial_phase = false;  // strict until the echo is learned: else a film's first second got out
  echo.suppressor.nearend_tuning.mask_lf.enr_transparent = 10;
  echo.suppressor.nearend_tuning.mask_lf.enr_suppress = 20;
  echo.suppressor.nearend_tuning.mask_hf.enr_transparent = 5;
  echo.suppressor.nearend_tuning.mask_hf.enr_suppress = 10;
  apm_ = webrtc::BuiltinAudioProcessingBuilder()
             .SetEchoCancellerConfig(echo, echo)
             .Build(webrtc::CreateEnvironment());

  apm_->ApplyConfig(config.ToWebrtcConfig());
  apm_->Initialize();
}

int AudioProcessingModule::process_stream(const int16_t* src,
                                          size_t src_len,
                                          int16_t* dst,
                                          size_t dst_len,
                                          int sample_rate,
                                          int num_channels) {
  webrtc::StreamConfig stream_cfg(sample_rate, num_channels);
  return apm_->ProcessStream(src, stream_cfg, stream_cfg, dst);
}

int AudioProcessingModule::process_reverse_stream(const int16_t* src,
                                                  size_t src_len,
                                                  int16_t* dst,
                                                  size_t dst_len,
                                                  int sample_rate,
                                                  int num_channels) {
  webrtc::StreamConfig stream_cfg(sample_rate, num_channels);
  return apm_->ProcessReverseStream(src, stream_cfg, stream_cfg, dst);
}

int AudioProcessingModule::set_stream_delay_ms(int delay_ms) {
  return apm_->set_stream_delay_ms(delay_ms);
}

std::unique_ptr<AudioProcessingModule> create_apm(
    bool echo_canceller_enabled,
    bool gain_controller_enabled,
    bool high_pass_filter_enabled,
    bool noise_suppression_enabled) {
  AudioProcessingConfig config;
  config.echo_canceller_enabled = echo_canceller_enabled;
  config.gain_controller_enabled = gain_controller_enabled;
  config.high_pass_filter_enabled = high_pass_filter_enabled;
  config.noise_suppression_enabled = noise_suppression_enabled;
  return std::make_unique<AudioProcessingModule>(config);
}

}  // namespace livekit_ffi
