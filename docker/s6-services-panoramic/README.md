# s6 services for panoramic

Panoramic's `agent-adp` participant type places these over the image's own services (`../s6-services`) when it
starts a container or pod. The overlay writes the exit records, log files, and ADP socket record that the harness
collects. No Dockerfile copies the overlay.

Under `dd-procmgrd`, the overlay in `../procmgr-panoramic/` writes the same files. Its ADP entry runs the `sockets`
script of this overlay.
