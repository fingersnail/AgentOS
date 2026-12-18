"""Image conversion, independent decoding and permissions in a real probe."""
import base64
from io import BytesIO
import json
from pathlib import Path
import sys

from PIL import Image, ImageChops, ImageStat

from differential import encode, exercise
from isolation import probe_lease
from probe import boot


def request(image, code, data, mode=0o400):
    q = dict(v=1, argv=['python3','-c',code], cwd='/images',
             files={'/images/sample.png':dict(mode=mode,data_b64=encode(data))},
             dirs={'/images':0o700})
    return json.loads(boot(image,json.dumps(q).encode(),15))


def main(image):
    with probe_lease():
        for mode,w,h in [('L',10,19),('RGBA',29,44),('RGB',600,600)]:
            source = Image.frombytes(mode,(w,h),bytes((i*37+i//23)%251 for i in range(w*h*len(mode))))
            payload=BytesIO()
            source.save(payload,format='PNG')
            output=request(image, """from PIL import Image
im=Image.open('sample.png')
print(im.mode,im.size,im.format,im.getpixel((1,3)))
rgb=im.convert('RGB')
rgb.save('color.png')
im.convert('L').save('gray.png')
rgb.save('lossy.jpg',quality=82)
""",payload.getvalue())
            assert output['status']==0,base64.b64decode(output['stderr_b64'])
            assert base64.b64decode(output['stdout_b64']).decode()==f'{source.mode} {source.size} PNG {source.getpixel((1,3))}\n'
            def read(name):
                entry=output['writes']['/images/'+name]
                assert entry['mode']==0o644
                decoded=Image.open(BytesIO(base64.b64decode(entry['data_b64'])))
                decoded.load()
                assert decoded.size==source.size
                return decoded
            rgb=source.convert('RGB')
            assert read('color.png').tobytes()==rgb.tobytes()
            assert read('gray.png').tobytes()==source.convert('L').tobytes()
            candidate=read('lossy.jpg')
            buf=BytesIO()
            rgb.save(buf,'JPEG',quality=82)
            assert base64.b64decode(output["writes"]["/images/lossy.jpg"]["data_b64"]) == buf.getvalue()
            ref=Image.open(buf)
            assert candidate.quantization==ref.quantization
            deviation=ImageStat.Stat(ImageChops.difference(candidate,ref)).mean
            print(mode,w,h,'JPEG decoded mean absolute error',deviation)
        for w,h in [(9,13),(49,38)]:
            surface=Image.new('RGB',(w,h))
            surface.putdata([(210,3,6)]*(w+1)+[(77,104,51)]*(w-1)+[(4,5,255)]*(w*h-2*w))
            png=BytesIO()
            surface.save(png,'PNG')
            exercise(image, ['-c', """from PIL import Image
import numpy as np
pic = np.array(Image.open('tile.png').convert('RGB'))
height,width,n = pic.shape
keys,counts=np.unique(pic.reshape(-1,3),axis=0,return_counts=True)
order=np.argsort(-counts)
for key,count in zip(keys[order][:3],counts[order][:3]):
    print(key,count)
a=(pic[:,:,0]<100) & (pic[:,:,1]>4)
y,x=np.ogrid[:height,:width]
for r in range(1,5):
    window=(x-r)**2+(y-2)**2 <= r**2
    print(a[window].sum(),window.sum(),window.sum(axis=0).tolist())
"""], {'tile.png':(0o400,png.getvalue())})
        for data,mode,error in [(payload.getvalue()[:-5],0o400,b'OSError'),(payload.getvalue(),0o000,b'PermissionError')]:
            o=request(image,"from PIL import Image; Image.open('sample.png').save('x.jpg')",data,mode)
            assert o['status']==1 and error in base64.b64decode(o['stderr_b64']) and not o['writes']
    print('3 conversions, 2 pixel computations and 2 image error cases passed')


if __name__=='__main__':
    main(Path(sys.argv[1]))
