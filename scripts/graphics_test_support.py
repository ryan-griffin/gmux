from base64 import b64encode


def command(options, pixels=b""):
    return b"\x1b_G" + options.encode() + b";" + b64encode(pixels) + b"\x1b\\"


def graphics(peer, condition=lambda _: True):
    return peer.until(lambda h: "graphics" in h and condition(h["graphics"]))["graphics"]
