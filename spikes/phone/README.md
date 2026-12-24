# phone-spike

A hardware spike, not part of Stitch: does an injected tap land on an iPhone
(iOS 27 or later) over USB, with nothing installed on it for the purpose? The
design, the results and what is open: `docs/design.md`, "Phone control".

It is a crate of its own, outside the workspace. It uses the `idevice` crate as
released, and the system's usbmuxd and pairing record. Tested on macOS only.

    cargo run -- doctor

lists what the phone still needs. Run without arguments for the commands.

Taps land, with the display stream open and without it (14 of 14, one phone).

The phone must be paired, unlocked, in Developer Mode, and not in use: a tap
goes to whatever is on the screen. A notification banner can cover the target
just before a tap, which then opens another app: this happened with a target
near the top. So the commands that tap take a capture you looked at, capture
again just before (some 0.7 s, which stays open), and send nothing when the
screen is another one. Keep targets away from the top. Captures may show
private content: keep them out of the repository, and delete them.

The controlled run, on Calculator's digit keys (placed for a 1206x2622 screen):

    cargo build --release && alias spike=target/release/phone-spike
    spike launch com.apple.calculator && sleep 5
    spike shot /tmp/ref.png                 # look at it: only Calculator?
    spike trial /tmp/ref.png /tmp/end.png   # the number shows what landed
    spike recover cut; spike recover stall  # no input
    spike clear /tmp/ref.png /tmp/clear.png
    spike status                            # no session left?

A banner is waited out; any other change stops the run.

`recover` breaks the link inside the process. The real cable is a test by hand:
`hold feedback 60`, unplug, plug in again, then `status` (is a stream still
open?) and the run above.
