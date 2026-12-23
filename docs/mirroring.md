# Show the screen of a phone

This is optional and uses [UxPlay](https://github.com/FDH2/UxPlay), a separate program that is not
part of Orchard. It works in the local network, not over the cable.

    sudo apt install uxplay avahi-daemon pulseaudio-utils gstreamer1.0-libav gstreamer1.0-plugins-bad
    sudo systemctl start avahi-daemon

1. Send & receive, “Show the screen of a phone here”, Make visible.
2. On the phone: Control Center, Screen Mirroring, choose the name of the computer.
3. Type the code that Orchard shows. A phone needs it once, until you choose Forget them.

F11 or Alt+Enter in the window of the picture fills the screen. Volume, mute and the output are in Orchard and change only
this sound. The receiver ends when you stop it, when no phone came in the chosen time, and with the
service.

## Good to know

- While it is on, every device in the network sees the name. It never runs without a code. Versions
  before 1.68 cannot ask for one, so Orchard refuses them.
- Orchard changes no firewall. If one is active, let the ports in that the page shows, and 5353 UDP.
- Guest networks often keep devices apart. Then no phone sees the computer.
- Protected films stay black.
- What was tested is that the receiver starts, waits and stops. A picture from a real iPhone was
  not tested.
