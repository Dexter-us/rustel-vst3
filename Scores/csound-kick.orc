; Rustel Csound Kick
; MIDI pitch in p4 is ignored; p5 is velocity from 0 to 127.
instr kick
  iRawVelocity = p5 / 127
  iVelocity limit iRawVelocity, 0, 1
  iStartFrequency = 105 + (iVelocity * 28)

  aPitch expon iStartFrequency, 0.085, 43
  kEnvelope madsr 0.001, 0.16, 0.0, 0.035
  aKick oscili iVelocity * 0.85 * kEnvelope, aPitch
  outs aKick, aKick
endin
