"""One-shot fake-model server for the supervisor's opt-in >90 s cold-wake test."""
import argparse
import threading

from test_protocol import FakeStream, SR, srv


class WireStream(FakeStream):
    def finalize(self, want_language):
        samples = sum(self.chunks)
        text = f"{samples} samples"
        ms = samples * 1000 // SR
        return {"Finalized": {
            "update": {"result_changed": True, "is_final": True, "revision": 2,
                       "input_received_ms": ms, "audio_committed_ms": ms, "buffered_ms": 0,
                       "committed_changed": True, "tentative_changed": False},
            "text": {"full": text, "committed": text, "tentative": ""},
            "language": "en" if want_language else None,
        }}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--delay", type=float, default=95)
    args = parser.parse_args()
    if args.delay <= 90:
        parser.error("--delay must be greater than 90 seconds")

    done = threading.Event()
    first_load = threading.Event()

    class OneShotServer(srv.Server):
        def process_request_thread(self, request, address):
            try:
                super().process_request_thread(request, address)
            finally:
                done.set()

    def ready():
        with srv.LIFE_LOCK:
            srv.ENGINE = object()
            srv.LIFE["loading"] = False
            srv.ENGINE_READY.set()

    with srv.LIFE_LOCK:
        srv.ENGINE = object()
        srv.LIFE.update(loading=False, busy=0)
        srv.ENGINE_READY.set()
    original_loaded_info = srv.loaded_info

    def loaded_then_unload():
        if first_load.is_set():
            raise RuntimeError("fixture accepts only one Load")
        first_load.set()
        info = original_loaded_info()
        with srv.LIFE_LOCK:
            srv.ENGINE = None
            srv.LIFE["loading"] = True
            srv.ENGINE_READY.clear()
        timer = threading.Timer(args.delay, ready)
        timer.daemon = True
        timer.start()
        return info

    srv.loaded_info = loaded_then_unload
    srv.Stream = WireStream
    with OneShotServer(("127.0.0.1", 0), srv.Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        print(f"PORT={server.server_address[1]}", flush=True)
        try:
            if not done.wait(args.delay + 120):
                raise TimeoutError("test client did not finish")
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
