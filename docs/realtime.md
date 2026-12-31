# Realtime voice

Use a native client capable of setting an Authorization header. Add a deployment
to the existing model_list or select **Realtime voice** as its model type:

    - model_name: Voice
      litellm_params:
        model: openai/gpt-realtime
        api_base: https://api.openai.com/v1
        api_key: os.environ/OPENAI_API_KEY
      model_info:
        id: a101beef
        mode: realtime
        max_concurrency: 4

Connect to ws://127.0.0.1:12390/v1/realtime?model=Voice with the gateway
Bearer credential. Use WSS outside local testing. URL-encode the case-sensitive
public model ID. Do not send Origin, subprotocols, or additional query parameters.
Only API-key deployments are supported. Upstream HTTP(S) bases map to WS(S);
the upstream key and model come from the selected deployment.

Wait for session.created. Send JSON text events such as session.update and
input_audio_buffer.append with Base64 audio in the negotiated format. Read
response.output_audio.delta concurrently. In manual turn mode, commit the input
buffer and send response.create. For barge-in, stop local playback, cancel active
generation and truncate the unplayed portion. Inspect each response.done status;
it ends a turn, not the socket. Close the socket to release the deployment slot.
Only handshake failures can switch deployments. Audio is never replayed.

Optional general_settings (integer seconds except for the byte limit):

    realtime_handshake_timeout_seconds: 10
    realtime_first_event_timeout_seconds: 15
    realtime_idle_timeout_seconds: 120
    realtime_session_limit_seconds: 3600
    realtime_max_message_bytes: 25165824

The handshake deadline applies per deployment. The idle limit also bounds
blocked writes. The global WebSocket frame limit caps both message directions.
Unauthenticated requests return 401, unsupported models 400, unknown models 404,
all slots busy 429, unavailable routes 503 and failed upstream handshakes 502.

The optional **realtime_voice** tool takes no arguments and returns a connection
guide using public model IDs. It neither starts a microphone nor generates a
file. Codex receives the guide inline. A client-provided tool takes precedence.
Disable this guidance with YOUNG_ROUTER_REALTIME_VOICE_GUIDANCE_ENABLED=0;
this does not disable the endpoint. WebRTC, standalone realtime transcription,
browser credentials and HTTP speech synthesis are separate capabilities.
