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

#include "livekit/video_decoder_factory.h"

// streamer: for the H.264 / H.265 hand-off decoder below.
#include "absl/strings/match.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video_codecs/h264_profile_level_id.h"
#include "modules/video_coding/include/video_error_codes.h"

#include <modules/video_coding/codecs/av1/av1_svc_config.h>
#include "api/environment/environment.h"
#include "api/video_codecs/av1_profile.h"
#include "api/video_codecs/sdp_video_format.h"
#include "livekit/objc_video_factory.h"
#include "media/base/media_constants.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/codecs/vp8/include/vp8.h"
#include "modules/video_coding/codecs/vp9/include/vp9.h"
#include "rtc_base/logging.h"

#if defined(RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY)
#include "modules/video_coding/codecs/av1/dav1d_decoder.h"  // nogncheck
#endif

#ifdef WEBRTC_ANDROID
#include "livekit/android.h"
#endif

#if defined(USE_NVIDIA_VIDEO_CODEC)
#include "nvidia/nvidia_decoder_factory.h"
#endif

// streamer: hand received H.264 and H.265 to the app: to pass on to others, and on Windows also
// to its own decoder (GPU).
// The app (Rust) defines these two functions.
// 1: the app decodes H.264 and H.265 itself. 0: it does not (the engine decodes).
extern "C" uint32_t streamer_rust_codecs();
// One whole H.264 or H.265 frame in Annex B form; width and height are 0 when the engine does not
// know them (they come with keyframes). Returns WEBRTC_VIDEO_CODEC_OK, .._ERROR (not taken, a
// keyframe is needed) or .._OK_REQUEST_KEYFRAME (taken, and ask the sender for a keyframe).
extern "C" int32_t streamer_video_frame(const uint8_t* data,
                                        size_t size,
                                        uint32_t width,
                                        uint32_t height,
                                        bool keyframe,
                                        int64_t render_time_ms);

namespace livekit_ffi {

namespace {

// streamer: gives one received frame to the app.
int32_t GiveToApp(const webrtc::EncodedImage& image, int64_t render_time_ms) {
  return streamer_video_frame(
      image.data(), image.size(), image._encodedWidth, image._encodedHeight,
      image.FrameType() == webrtc::VideoFrameType::kVideoFrameKey,
      render_time_ms);
}

// streamer: gives each received frame to the app, then decodes it with the engine's own decoder
// (Mac).
class TappedDecoder : public webrtc::VideoDecoder {
 public:
  explicit TappedDecoder(std::unique_ptr<webrtc::VideoDecoder> decoder)
      : decoder_(std::move(decoder)) {}

  bool Configure(const Settings& settings) override {
    return decoder_->Configure(settings);
  }

  int32_t Decode(const webrtc::EncodedImage& image,
                 int64_t render_time_ms) override {
    const int32_t app = GiveToApp(image, render_time_ms);
    const int32_t decoded = decoder_->Decode(image, render_time_ms);
    return decoded == WEBRTC_VIDEO_CODEC_OK ? app : decoded;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    return decoder_->RegisterDecodeCompleteCallback(callback);
  }

  int32_t Release() override { return decoder_->Release(); }

  DecoderInfo GetDecoderInfo() const override {
    return decoder_->GetDecoderInfo();
  }

  const char* ImplementationName() const override {
    return decoder_->ImplementationName();
  }

 private:
  const std::unique_ptr<webrtc::VideoDecoder> decoder_;
};

// streamer: a "decoder" that only passes each whole frame (Annex B, with parameter sets before
// keyframes) to the app. The engine still does everything before this point: jitter buffer,
// resends, keyframe requests, timing. Frames come here when the engine wants them decoded.
class RustDecoder : public webrtc::VideoDecoder {
 public:
  bool Configure(const Settings&) override { return true; }

  int32_t Decode(const webrtc::EncodedImage& image,
                 int64_t render_time_ms) override {
    if (image.size() == 0) return WEBRTC_VIDEO_CODEC_ERROR;
    // On an error the engine asks the sender for a keyframe, again and again until one comes.
    const int32_t app = GiveToApp(image, render_time_ms);
    if (app == WEBRTC_VIDEO_CODEC_ERROR) return app;
    // Tell the engine the frame is done, with a tiny black stand-in picture (the real one
    // is on our GPU). Without this the engine counts every frame as dropped, and its timing
    // (jitter buffer size, freeze detection) goes wrong.
    if (callback_) {
      if (!stand_in_) {
        stand_in_ = webrtc::I420Buffer::Create(2, 2);
        webrtc::I420Buffer::SetBlack(stand_in_.get());
      }
      webrtc::VideoFrame frame = webrtc::VideoFrame::Builder()
                                     .set_video_frame_buffer(stand_in_)
                                     .set_rtp_timestamp(image.RtpTimestamp())
                                     .build();
      callback_->Decoded(frame, std::nullopt, std::nullopt);
    }
    return app;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override { return WEBRTC_VIDEO_CODEC_OK; }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "streamer (Rust)";
    info.is_hardware_accelerated = true;
    return info;
  }

  const char* ImplementationName() const override { return "streamer (Rust)"; }

 private:
  webrtc::DecodedImageCallback* callback_ = nullptr;
  webrtc::scoped_refptr<webrtc::I420Buffer> stand_in_;
};

class RustDecoderFactory : public webrtc::VideoDecoderFactory {
 public:
  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    // H.265, and the two H.264 versions the Mac's video chip makes. Offering more H.264
    // versions lets the sender pick one that only its software encoder can make.
    std::vector<webrtc::SdpVideoFormat> formats = {webrtc::SdpVideoFormat("H265")};
    for (auto profile : {webrtc::H264Profile::kProfileConstrainedHigh,
                         webrtc::H264Profile::kProfileConstrainedBaseline}) {
      formats.push_back(webrtc::CreateH264Format(
          profile, webrtc::H264Level::kLevel5_2, "1"));
    }
    return formats;
  }

  std::unique_ptr<webrtc::VideoDecoder> Create(
      const webrtc::Environment&,
      const webrtc::SdpVideoFormat&) override {
    return std::make_unique<RustDecoder>();
  }
};

// streamer: the platform decoder for a received stream, with the app listening in.
std::unique_ptr<webrtc::VideoDecoder> Tapped(
    std::unique_ptr<webrtc::VideoDecoder> decoder) {
  if (!decoder || streamer_rust_codecs() != 0) return decoder;  // RustDecoder gives them itself
  return std::make_unique<TappedDecoder>(std::move(decoder));
}

// H264Decoder::IsSupported() only reflects the WEBRTC_USE_H264 build flag;
// desktop prebuilts link an FFmpeg without the H.264 codec, which only
// surfaces when Configure() fails at runtime ("FFmpeg H.264 decoder not
// found"). Probe once so the SDP does not advertise decode support the
// internal decoder cannot deliver.
bool IsInternalH264DecoderAvailable() {
  if (!webrtc::H264Decoder::IsSupported()) {
    RTC_LOG(LS_WARNING) << "Internal H264 decoder not compiled in "
                           "(WEBRTC_USE_H264 off)";
    return false;
  }
  auto decoder = webrtc::H264Decoder::Create();
  if (!decoder) {
    RTC_LOG(LS_WARNING) << "H264Decoder::Create() returned null";
    return false;
  }
  webrtc::VideoDecoder::Settings settings;
  settings.set_codec_type(webrtc::kVideoCodecH264);
  if (!decoder->Configure(settings)) {
    RTC_LOG(LS_WARNING) << "Internal H264 decoder failed to configure; "
                           "FFmpeg likely lacks the H.264 codec";
    return false;
  }
  return true;
}
}  // namespace

VideoDecoderFactory::VideoDecoderFactory()
    : internal_h264_decoder_works_(IsInternalH264DecoderAvailable()) {
  // streamer: first, so its formats win over the platform decoders.
  if (streamer_rust_codecs() != 0) {
    factories_.push_back(std::make_unique<RustDecoderFactory>());
  }
#ifdef __APPLE__
  factories_.push_back(livekit_ffi::CreateObjCVideoDecoderFactory());
#endif

#ifdef WEBRTC_ANDROID
  factories_.push_back(CreateAndroidVideoDecoderFactory());
#endif

#if defined(USE_NVIDIA_VIDEO_CODEC)
  if (webrtc::NvidiaVideoDecoderFactory::IsSupported()) {
    factories_.push_back(std::make_unique<webrtc::NvidiaVideoDecoderFactory>());
  }
#endif

  if (!internal_h264_decoder_works_) {
    RTC_LOG(LS_WARNING) << "Internal H264 decoder is unavailable, "
                           "not advertising its formats";
  }
}

std::vector<webrtc::SdpVideoFormat> VideoDecoderFactory::GetSupportedFormats()
    const {
  std::vector<webrtc::SdpVideoFormat> formats;

  for (const auto& factory : factories_) {
    auto supported_formats = factory->GetSupportedFormats();
    formats.insert(formats.end(), supported_formats.begin(),
                   supported_formats.end());
  }

  formats.push_back(webrtc::SdpVideoFormat(webrtc::kVp8CodecName));
  for (const webrtc::SdpVideoFormat& format :
       webrtc::SupportedVP9DecoderCodecs())
    formats.push_back(format);
  if (internal_h264_decoder_works_) {
    for (const webrtc::SdpVideoFormat& h264_format :
         webrtc::SupportedH264DecoderCodecs()) {
      formats.push_back(h264_format);
    }
  }

  formats.push_back(webrtc::SdpVideoFormat(
      webrtc::SdpVideoFormat::AV1Profile0(),
      webrtc::LibaomAv1EncoderSupportedScalabilityModes()));
  return formats;
}

VideoDecoderFactory::CodecSupport VideoDecoderFactory::QueryCodecSupport(
    const webrtc::SdpVideoFormat& format,
    bool reference_scaling) const {
  if (reference_scaling) {
    webrtc::VideoCodecType codec =
        webrtc::PayloadStringToCodecType(format.name);
    if (codec != webrtc::kVideoCodecVP9 && codec != webrtc::kVideoCodecAV1) {
      return {/*is_supported=*/false, /*is_power_efficient=*/false};
    }
  }

  CodecSupport codec_support;
  codec_support.is_supported = format.IsCodecInList(GetSupportedFormats());
  return codec_support;
}

std::unique_ptr<webrtc::VideoDecoder> VideoDecoderFactory::Create(
    const webrtc::Environment& env, const webrtc::SdpVideoFormat& format) {
  for (const auto& factory : factories_) {
    for (const auto& supported_format : factory->GetSupportedFormats()) {
      if (supported_format.IsSameCodec(format))
        return Tapped(factory->Create(env, format));
    }
  }

  // IsSameCodec treats H.264 packetization-modes as distinct codecs, so when
  // the SFU sends mode=0 but the platform factory only advertises mode=1 the
  // strict match above fails. Retry with the factory's packetization-mode so
  // only that parameter is relaxed while the profile-level-id check is kept.
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName)) {
    for (const auto& factory : factories_) {
      for (const auto& sf : factory->GetSupportedFormats()) {
        if (!absl::EqualsIgnoreCase(sf.name, webrtc::kH264CodecName))
          continue;
        auto adjusted = format;
        auto it = sf.parameters.find("packetization-mode");
        if (it != sf.parameters.end())
          adjusted.parameters["packetization-mode"] = it->second;
        else
          adjusted.parameters.erase("packetization-mode");
        if (sf.IsSameCodec(adjusted))
          return Tapped(factory->Create(env, adjusted));
      }
    }
  }

  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp8CodecName))
    return webrtc::CreateVp8Decoder(env);
  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp9CodecName))
    return webrtc::VP9Decoder::Create();
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName) &&
      internal_h264_decoder_works_)
    return webrtc::H264Decoder::Create();


#if defined(RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY)
  if (absl::EqualsIgnoreCase(format.name, webrtc::kAv1CodecName)) {
    return webrtc::CreateDav1dDecoder();
  }
#endif


  RTC_LOG(LS_ERROR) << "No VideoDecoder found for " << format.name;
  return nullptr;
}

}  // namespace livekit_ffi
