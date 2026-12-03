# Remote Control

To use HULK remote control on a K1, [provision a fresh HULKs environment](pepsi.md#fresh-hulks-provisioning) and upload HULK. To return to the Jetson base, follow [Boot selection and recovery](pepsi.md#boot-selection-and-recovery).

## Controls

Put the robot in `Initial`, then press Start on the controller to enable remote control.
Remote control cannot override `Damping`, `Prepare`, or `Stop`.

| Control | Action |
| --- | --- |
| Press Start | Toggle remote control on/off (starts off) |
| Primary state changes | Disable remote control |
| Controller disconnected or input stale | Stand while remote control remains enabled |
| Left stick up/down | Walk forward/backward |
| Left stick left/right | Walk sideways |
| Right stick left/right | Turn the robot |
| D-pad left/right | Move the head left/right |
| D-pad up/down | Move the head up/down |
| Hold left shoulder, L1/LB | Rumpelstilzchen kick |
| Hold right shoulder, R1/RB | Schlong kick |
| Analog triggers, L2/LT and R2/RT | Unbound |
| Right stick up/down | Unbound |

Provisioning disables Booster's built-in remote controller and other conflicting services; see the Pepsi provisioning section for the workflow.
