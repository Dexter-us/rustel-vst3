; Rustel Csound Closed Hi-Hat
; MIDI pitch in p4 is ignored; p5 is velocity from 0 to 127.
instr closed_hat
  iRawVelocity = p5 / 127
  iVelocity limit iRawVelocity, 0, 1

  kEnvelope madsr 0.001, 0.035, 0.0, 0.025
  ; Raised for a clearer hat while retaining velocity response and headroom.
  aNoise rand iVelocity * 0.72
  aMetal butterbp aNoise, 8000, 5000
  aHat = aMetal * kEnvelope
  outs aHat, aHat
endin
