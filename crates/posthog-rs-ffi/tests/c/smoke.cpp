// Compiled by CI as C++ against the generated header to check that it
// links and that a disabled client accepts calls without a network.
#include "posthog.h"

#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>

static_assert(sizeof(PostHogStatus) == sizeof(int32_t), "PostHogStatus must match the library");
static_assert(sizeof(PostHogFlagState) == sizeof(int32_t), "PostHogFlagState must match the library");
static_assert(sizeof(PostHogPersonProfiles) == sizeof(int32_t), "PostHogPersonProfiles must match the library");
static_assert(sizeof(PostHogSessionMode) == sizeof(int32_t), "PostHogSessionMode must match the library");
static_assert(sizeof(PostHogFlagReporting) == sizeof(int32_t), "PostHogFlagReporting must match the library");
static_assert(sizeof(PostHogCaptureOutcome) == sizeof(int32_t), "PostHogCaptureOutcome must match the library");
static_assert(sizeof(PostHogPersistenceOutcome) == sizeof(int32_t), "PostHogPersistenceOutcome must match the library");
static_assert(sizeof(PostHogDeliveryOutcome) == sizeof(int32_t), "PostHogDeliveryOutcome must match the library");
static_assert(sizeof(PostHogFrameUnavailable) == sizeof(int32_t), "PostHogFrameUnavailable must match the library");
static_assert(sizeof(PostHogSubmitOutcome) == sizeof(int32_t), "PostHogSubmitOutcome must match the library");

int main() {
  std::unique_ptr<PostHogOptions, decltype(&posthog_options_free)> options(
      posthog_options_new(""), posthog_options_free);
  std::unique_ptr<PostHogClient, decltype(&posthog_client_free)> client(
      posthog_client_new(options.get()), posthog_client_free);
  std::unique_ptr<PostHogEvent, decltype(&posthog_event_free)> event(
      posthog_event_new("smoke", "user-1"), posthog_event_free);
  if (!client || !event) return 1;

  if (posthog_event_set_property_json(event.get(), "k", "{") != POSTHOG_STATUS_INVALID_JSON) return 2;
  const char *error = posthog_last_error();
  if (error == nullptr || std::strstr(error, "value_json") == nullptr) return 3;
  if (posthog_capture(client.get(), event.get()) != POSTHOG_STATUS_OK) return 4;

  PostHogFlags *flags = nullptr;
  if (posthog_evaluate_flags(client.get(), "user-1", nullptr, &flags) != POSTHOG_STATUS_OK) return 5;
  PostHogFlagState state = POSTHOG_FLAG_STATE_ENABLED;
  if (posthog_flags_get_flag(flags, "beta", &state, nullptr) != POSTHOG_STATUS_OK) return 7;
  posthog_flags_free(flags);
  if (state != POSTHOG_FLAG_STATE_NOT_FOUND) return 6;

  std::unique_ptr<PostHogStatefulConfig, decltype(&posthog_stateful_config_free)> stateful_cfg(
      posthog_stateful_config_new("phc_smoke"), posthog_stateful_config_free);
  if (!stateful_cfg) return 8;
  if (posthog_stateful_config_set_storage_dir(stateful_cfg.get(), nullptr) != POSTHOG_STATUS_OK) return 9;
  if (posthog_stateful_config_set_disabled(stateful_cfg.get(), true) != POSTHOG_STATUS_OK) return 10;
  std::unique_ptr<PostHogStatefulClient, decltype(&posthog_stateful_client_free)> stateful_client(
      posthog_stateful_client_new(stateful_cfg.get()), posthog_stateful_client_free);
  if (!stateful_client) return 11;
  if (!posthog_stateful_is_disabled(stateful_client.get())) return 12;
  if (posthog_stateful_is_session_active(stateful_client.get())) return 13;
  if (posthog_stateful_replay_is_active(stateful_client.get())) return 14;
  PostHogCaptureOutcome capture_outcome = POSTHOG_CAPTURE_ACCEPTED;
  if (posthog_stateful_capture(stateful_client.get(), "smoke", nullptr, nullptr, &capture_outcome) != POSTHOG_STATUS_OK) return 15;
  if (capture_outcome != POSTHOG_CAPTURE_DISABLED) return 16;
  if (posthog_stateful_detach_callbacks(stateful_client.get()) != POSTHOG_STATUS_OK) return 17;

  std::printf("posthog-rs-ffi OK\n");
  return 0;
}
