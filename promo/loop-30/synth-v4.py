"""Original ambient electronic pad arrangement, 128 BPM, exactly 16 bars."""
import math,array,wave
SR=48000;N=SR*30;beat=60/128
out=[array.array('f',[0])*N for _ in range(2)]
# Rich periodic pads: Cmaj9, warm lower octave, airy fifths, slow stereo motion.
for i in range(N):
 t=i/SR;phase=2*math.pi*t/30
 for c in range(2):
  v=0
  for k,freq in enumerate([65.4064,130.8128,164.8138,195.9977,246.9417,293.6648]):
   freq=round(freq*30)/30
   swell=.65+.25*math.sin(phase*(1+k%3)+k*.8+c*.25)
   v+=math.sin(2*math.pi*freq*t+.12*math.sin(phase*2+k))*.035*swell
   v+=math.sin(2*math.pi*(round((freq+.10)*30)/30)*t+c*.35)*.012*swell
  out[c][i]=v
# Restrained syncopation; no lead, no arpeggio.
for step in range(128):
 bar=step//8;pos=step%8;start=step*beat/2+(beat*.045 if step%2 else 0)
 for j in range(int(.23*SR)):
  u=j/SR;idx=(round(start*SR)+j)%N
  kick=math.sin(2*math.pi*(44*u+5*(1-math.exp(-u*35))))*math.exp(-u*24)*.11 if pos in ([0,5] if bar%2 else [0,4]) else 0
  hat=math.sin(2*math.pi*7127*u)*math.sin(2*math.pi*5311*u)*math.exp(-u*110)*(.012+.008*math.sin(step*1.7)**2)
  rim=math.sin(2*math.pi*1200*u)*math.exp(-u*100)*(.025 if pos in [2,6] else .008 if pos==7 and bar%4==3 else 0)
  for c in range(2):out[c][idx]+=kick+hat+rim
peak=max(max(abs(v) for v in ch) for ch in out);pcm=array.array('h')
for i in range(N):
 for c in range(2):pcm.append(round(out[c][i]/peak*.55*32767*min(1, math.sin(min(i,N-1-i)/SR/.02*math.pi/2)**2 if min(i,N-1-i)<SR*.02 else 1)))
with wave.open('public/flow-v4.wav','wb') as w:w.setnchannels(2);w.setsampwidth(2);w.setframerate(SR);w.writeframes(pcm.tobytes())
print('Pad score ready: 30 s, no lead melody')
