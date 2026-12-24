# phone-spike

A hardware spike, not part of Stitch: does an injected tap land on an iPhone
(iOS 27 or later) over USB, with nothing installed on it for the purpose? The
design, the results and what is open: `docs/design.md`, "Phone control".

It is a crate of its own, outside the workspace. It uses the `idevice` crate as
released, and the system's usbmuxd and pairing record. Tested on macOS only.

    cargo run -- doctor

lists what the phone still needs. Run without arguments for the commands.

The phone must be paired, unlocked, in Developer Mode, and not in use: a tap
goes to whatever is on the screen. So `tap` takes a capture you looked at
(`expected.png`), captures again just before, and sends nothing when the two
differ. That leaves the short time between that capture and the tap. Captures
may show private content: keep them out of the repository, and delete them.

A run, with a target that is harmless and reversible:

    cargo run -- launch com.apple.calculator
    cargo run -- shot /tmp/before.png              # look at it
    cargo run -- tap 0.903 0.0967 none /tmp/before.png /tmp/none.png
    cargo run -- tap 0.903 0.0967 feedback /tmp/before.png /tmp/feedback.png

That point is Calculator's mode button on a 1206x2622 screen: it opens a menu.

`recover cut` and `recover stall` break the link inside the process. The real
cable is a test by hand: `hold feedback 60`, unplug, plug in again, then
`status` (is a stream still open?) and a `tap`.
