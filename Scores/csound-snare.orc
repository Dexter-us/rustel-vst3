; Rustel Csound Snare
; MIDI pitch in p4 is ignored; p5 is velocity from 0 to 127.
instr snare
  iRawVelocity = p5 / 127
  iVelocity limit iRawVelocity, 0, 1

  kEnvelope madsr 0.001, 0.11, 0.0, 0.04
  aNoise rand iVelocity * 0.42
  aSnap butterhp aNoise, 1400
  aBody oscili iVelocity * 0.22 * kEnvelope, 185
  aSnare = (aSnap * kEnvelope * 0.72) + aBody
  outs aSnare, aSnare
endin
