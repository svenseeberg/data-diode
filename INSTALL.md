# Setting up OpenBSD on Raspberry Pi 4B
## Prepare USB drive with OpenBSD installer
1. Got to the [download](https://www.openbsd.org/faq/faq4.html#Download) page and retrieve install installXX.img for arm64.
1. Flash the install firmware to a USB drive:
   ```
   sudo dd if=/home/user/Downloads/installXX.img of=/dev/sdb
   ```
## Prepare SD card with UEFI firmware
1. Download a current version of the [Raspberry Pi 4 UEFI Firmware](https://github.com/pftf/RPi4/tags), then unzip the files:
   ```
   mkdir /tmp/rpi-firmware
   cd /tmp/rpi-firmware
   wget https://github.com/pftf/RPi4/releases/download/v1.41/RPi4_UEFI_Firmware_v1.41.zip
   unzip RPi4_UEFI_Firmware_v1.41.zip
   ```
1. Create a boot partition with at least 20 MB, for example with `parted`:
   ```
   sudo parted /dev/mmcblk0
   (parted) mkpart
   Partition type?  primary/extended? primary
   File system type?  [ext2]? fat16
   Start? 1M
   End? 50M
   (parted) set 1 boot on
   (parted) quit
   ```
1. Mount the first partition of the SD card and copy the UEFI firmware:
   ```
   sudo mount /dev/mmcblk0p1 /mnt
   sudo cp /tmp/rpi-firmware/RPi4_UEFI_Firmware_v1.41/* /mnt/
   ```
1. Edit the `/mnt/config.txt` and disable the WIFI and Bluetooth adapters by adding the following lines:
   ```
   dtoverlay=disable-wifi
   dtoverlay=disable-bt
   ```
1. Unmount the SD card:
   ```
   sudo umount /mnt/
   ```
1. Plug the SD card and USB drive into the RPi and power up.
1. Use the ESC key to open the UEFI Firmware and use the Boot Manager to boot the installer from the USB drive.
1. Install OpenBSD.

# Hardware setup
1. Attach one USB Ethernet adapters to each Raspberry Pi. Use the (blue) USB 3 ports.
1. Connect the USB Ethernet adapters to the fiber converters.
1. Use the fiber signal splitter to send the Tx signal from the sender back into the sender Rx and into the receiver Rx.
1. Set up the power supply for both RPis.
1. Optional: Flash the `SerialMonitor/SerialMonitor.ino` sketch on the Arduino, or
   flash the prebuilt `arduino_lcd-<board>.hex` from the release page with avrdude:
   `avrdude -p atmega328p -c arduino -P <port> -b 115200 -U flash:w:arduino_lcd-uno.hex:i`
1. Optional: Connect the Arduino via USB to the receiving RPi.

## Configure UEFI and install OpenBSD
1. When the UEFI logo appears, hit the ESC key to enter the setup.
1. Use the boot options to boot the USB drive. If problems occur, have a look at [AshyIsMe/openbsd-rpi4](https://github.com/AshyIsMe/openbsd-rpi4).
1. Run the installer and install OpenBSD to suite your needs. The default settings should be fine in most cases.
1. If you did overwrite the boot partition during installation, copy the files from `/tmp/rpi-firmware/` into the boot partition again. Don't forget to edit the `config.txt`.
1. Go to the UEFI "Boot Maintenance Manager" > "Boot Options" and create a new boot entry with the EFI file.
1. Change the boot order to boot the OpenBSD efi file first.
1. Boot and log in as root.
1. Configure the additional USB network [interface](https://man.openbsd.org/hostname.if.5). Assign `10.125.125.1/24` on the sender and `10.125.125.2/24` on the receiver.

# Diode setup
The diode is installed from the OpenBSD package attached to each
[release](https://github.com/svenseeberg/data-diode/releases). Pick the
package matching the OpenBSD release on your Pis (`uname -r`), e.g.
`diode-4.2.0-openbsd80.tgz` for OpenBSD 8.0. The same package contains both
the sender and the receiver.

Set up the sender first: it has internet access and is used to download the
package for the receiver.

## Sender setup
1. Create a user `diode`:
   ```sh
   adduser diode
   ```
1. Install the package:
   ```sh
   V=4.2.0
   R=$(uname -r | tr -d .)
   pkg_add -D unsigned \
       https://github.com/svenseeberg/data-diode/releases/download/v$V/diode-$V-openbsd$R.tgz
   ```
1. Create the directory from which the files are read:
   ```sh
   mkdir -p /home/diode/send
   chown diode /home/diode/send
   ```
1. Set the flags. Optional: to enable UDP packet forwarding, append `--udp-port PORTNUM --udp-ip IPADDR`.
   ```sh
   rcctl set diode_send flags --directory /home/diode/send
   ```
1. Enable the service:
   ```sh
   rcctl enable diode_send
   rcctl start diode_send
   ```

## Receiver setup
1. Create a user `diode`:
   ```sh
   adduser diode
   ```
1. Optional: if you're using an Arduino with display, allow the `diode` user to write to the serial port:
   ```sh
   usermod -G dialer diode
   ```
1. Transfer the package to the receiver, e.g. by dropping it into `/home/diode/send` on an already
   running diode, or with a USB drive. Keep the file name unchanged, `pkg_add` requires it to match
   the package name. Then install it:
   ```sh
   pkg_add -D unsigned ./diode-4.2.0-openbsd80.tgz
   ```
1. Create the directory to which the received files are written:
   ```sh
   mkdir -p /home/diode/receive
   chown diode /home/diode/receive
   ```
1. Set the flags. Remove `--arduino /dev/cuaU0` if you do not have an Arduino with LCD display
   connected. Optional: to enable UDP packet forwarding, append
   `--udp-target-port PORTNUM --udp-target-ip IPADDR`.
   ```sh
   rcctl set diode_receive flags --directory /home/diode/receive --arduino /dev/cuaU0
   ```
1. Enable the service:
   ```sh
   rcctl enable diode_receive
   rcctl start diode_receive
   ```

Use `rcctl set` rather than editing `/etc/rc.d/diode_*`: the scripts belong to the package and are
replaced on updates.

## Optional: encrypt and authenticate packets with a pre-shared key
With a key configured on both sides, everything on the link is encrypted
(AES-256) and the receiver only accepts packets that carry a valid HMAC from
the sender. Without it, the link is in clear and anything that reaches the
receiver's UDP port is accepted.

Both sides need the same key. While only one side has it, no files get
through, and the sender still deletes what it sends, so do not drop files
into the send directory during the change.

1. On the sender, create the key and make it readable by `diode` only:
   ```sh
   openssl rand -hex 32 > /etc/diode.key
   chown diode /etc/diode.key
   chmod 400 /etc/diode.key
   ```
1. Copy the same file to `/etc/diode.key` on the receiver with a USB drive or
   by typing it in, with the same owner and mode. Do not send the key through
   the diode: it would cross the link unprotected.
1. Add `--key-file /etc/diode.key` to the flags on both sides and restart:
   ```sh
   rcctl set diode_send flags --directory /home/diode/send --key-file /etc/diode.key
   rcctl restart diode_send
   ```
   ```sh
   rcctl set diode_receive flags --directory /home/diode/receive --arduino /dev/cuaU0 --key-file /etc/diode.key
   rcctl restart diode_receive
   ```
1. Check the log on both sides for `Packet encryption and authentication
   enabled`. The receiver logs `Dropped packets: ...` when it rejects
   something, e.g. because the keys differ.

The key must be at least 32 bytes; surrounding whitespace is ignored. If the
file is configured but missing or too short, the daemon refuses to start.

Independently of the key, restrict the diode port to the diode interface on
the receiver. Example for `/etc/pf.conf` (adjust interface and port, then
`pfctl -f /etc/pf.conf`):
```
block in quick on ! axen0 proto udp to port 5005
```

## Optional: set the receiver's clock from the sender
The internal network has no NTP server, so the receiver's clock drifts. The
sender (which gets its time from NTP on the online network) can send its
clock through the diode every couple of minutes while it is not sending
files, and the receiver can set its clock from it. Both are off by default.
Set up the key from the previous section first: without it, any host that
can reach the receiver's port can set its clock.

1. On the sender, add `--send-time 120` (seconds between time packets):
   ```sh
   rcctl set diode_send flags --directory /home/diode/send --key-file /etc/diode.key --send-time 120
   rcctl restart diode_send
   ```
1. On the receiver, setting the clock needs root. Start the daemon as root
   with `--set-clock --user diode`: it immediately forks a small helper that
   keeps root only to set the time, and continues as `diode` itself. Disable
   `ntpd` there, since it has no reachable server anyway:
   ```sh
   rcctl stop ntpd
   rcctl disable ntpd
   rcctl set diode_receive user root
   rcctl set diode_receive flags --directory /home/diode/receive --arduino /dev/cuaU0 --key-file /etc/diode.key --set-clock --user diode
   rcctl restart diode_receive
   ```
1. The receiver logs `Clock helper started` and `Running as user diode`,
   and `Clock stepped by ... s` whenever it corrects more than one second.
   Smaller differences are slewed gradually without a log line.

On Linux, run the receiver unit with `User=root` and add
`--set-clock --user diode` to `ExecStart` (see the comment in
`etc/systemd/diode-receive.service`), and disable `systemd-timesyncd`.

### Serving the time to the internal network
OpenBSD's `ntpd` only serves time once it has synced to a source of its own,
so it cannot simply redistribute a clock set by `--set-clock`. Instead, the
receiver can answer NTP requests itself on the loopback address with the
sender's time, and `ntpd` uses that as its server, disciplines the clock and
serves the internal network.

1. Set up the sender and receiver as above, then add
   `--ntp-listen 127.0.0.1:123` to the receiver flags (binding port 123 is why
   it still has to start as root):
   ```sh
   rcctl set diode_receive flags --directory /home/diode/receive --arduino /dev/cuaU0 --key-file /etc/diode.key --set-clock --ntp-listen 127.0.0.1:123 --user diode
   rcctl restart diode_receive
   ```
   With `--ntp-listen`, the clock helper only steps offsets of one second or
   more (for example right after a reboot, since the Raspberry Pi has no
   battery-backed clock and `ntpd` only steps in its first seconds after
   boot); everything smaller is left to `ntpd`.
1. Configure `/etc/ntpd.conf` on the receiver. `ntpd` must not listen on
   `127.0.0.1` itself, so give it the internal address explicitly. `trusted`
   is needed because no HTTPS constraints can be reached:
   ```
   listen on 192.168.1.10
   server 127.0.0.1 trusted
   ```
   Then enable it again:
   ```sh
   rcctl enable ntpd
   rcctl restart ntpd
   ```
1. Allow NTP from the internal network only, never on the diode interface,
   in `/etc/pf.conf`:
   ```
   pass in on <internal_if> proto udp to port 123
   ```
1. Check with `ntpctl -s all`: after the next time packet the peer
   `127.0.0.1` is valid and the status reads `clock synced, stratum 3`.
   Clients in the internal network use `server 192.168.1.10` in their own
   `ntpd.conf`.

If no time packet has arrived for `--ntp-max-age` seconds (default 600,
i.e. well above the 120 s interval), the receiver reports itself as not
synchronized, `ntpd` stops following it and, once its own estimate ages
out, stops serving the internal network.

On Linux, the same works with chrony (`server 127.0.0.1 iburst`) or ntpsec
instead of OpenBSD's `ntpd`.

## Updating the diode
Install the newer package the same way (sender first, then transfer it to the receiver) and restart
the services:
```sh
pkg_add -D unsigned ./diode-<version>-openbsd<release>.tgz
rcctl restart diode_send      # or diode_receive
```

## Without the package
On OpenBSD releases without a package, or on Linux, build the binaries from source (see
[README.md](README.md#building-from-source)), copy them to `/usr/local/bin/` and the scripts from
`etc/rc.d/` (OpenBSD) or `etc/systemd/` (Linux) into place.

## Set Up OpenBSD Mirror on Receiver

1. To serve received files in the internal network via HTTP, edit the `/etc/httpd.conf` on your receiver Pi:

   ```
   chroot /home/diode/receive

   server "default" {
       listen on * port 80
       directory auto index
       root "/www"
   }
   ```

1. Start the daemon:

   ```sh
   rcctl start httpd
   rcctl enable httpd
   ```

   Now, if you copy files into the `/home/diode/send/www` directory on the sender, the files will be available via HTTP in the internal network.

1. You can now edit the `/etc/installurl` file on all your machines in the internal network and set the path to the IP adress of your receiver Pi:

   ```
   http://10.0.0.1/pub/OpenBSD
   ```

The [UPDATE.md](UPDATE.md) describes how to download and transfer the necessary files for updating the base system and packages.

## Test UDP Packet Forwarding

1. On the receiver (or another machine in the internal network) start netcat in listen mode:
   ```bash
   nc -u -l $TARGET_PORT > received.txt
   ```
1. On the sender (or another machine in the online network) use netcat to send a test file. Use pipeview for rate limiting:
   ```bash
   cat testfile.txt | pv -L 700000 | nc -u $SENDER_PI_IP $LISTEN_PORT
   ```
