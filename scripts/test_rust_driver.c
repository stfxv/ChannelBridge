// A fake HAL using Apple's real C interface to call the Rust dynamic library.
// No driver installation, physical device or microphone capture is involved.
#include <CoreAudio/AudioServerPlugIn.h>
#include <assert.h>
#include <dlfcn.h>
#include <mach/mach_time.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#ifdef CHANNELBRIDGE_PRODUCTION
#define EXPECTED_UID CFSTR("ChannelBridge_UID")
#define EXPECTED_NAME CFSTR("ChannelBridge Mic")
#else
#define EXPECTED_UID CFSTR("ChannelBridge_Rust_Test_UID")
#define EXPECTED_NAME CFSTR("ChannelBridge Mic (Rust Test)")
#endif
enum { Plugin = 1, Device = 2, Input = 3, Output = 4 };
static _Atomic UInt64 pending_action;
static _Atomic int block_failed_request;
static OSStatus changed(AudioServerPlugInHostRef h, AudioObjectID id, UInt32 n, const AudioObjectPropertyAddress *a) { return 0; }
static OSStatus copy_storage(AudioServerPlugInHostRef h, CFStringRef key, CFPropertyListRef *out) { *out = NULL; return 0; }
static OSStatus write_storage(AudioServerPlugInHostRef h, CFStringRef key, CFPropertyListRef value) { return 0; }
static OSStatus delete_storage(AudioServerPlugInHostRef h, CFStringRef key) { return 0; }
static OSStatus request_change(AudioServerPlugInHostRef h, AudioObjectID id, UInt64 action, void *info) {
    assert(id == Device);
    if (atomic_load(&block_failed_request)) {
        atomic_store(&pending_action, action);
        while (atomic_load(&block_failed_request)) usleep(1000);
        return -1;
    }
    atomic_store(&pending_action, action);
    return 0;
}
static UInt64 wait_action(void) {
    for (int i=0;i<2000 && atomic_load(&pending_action)==0;i++) usleep(1000);
    UInt64 action=atomic_exchange(&pending_action,0);
    assert(action!=0);
    return action;
}
static AudioObjectPropertyAddress address(UInt32 selector) {
    return (AudioObjectPropertyAddress){selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
}
static AudioServerPlugInDriverRef driver;
static UInt32 get_u32(AudioObjectID id, UInt32 selector) {
    AudioObjectPropertyAddress a=address(selector); UInt32 value=0, size=0;
    assert((*driver)->GetPropertyData(driver,id,0,&a,0,NULL,sizeof(value),&size,&value)==0);
    assert(size==sizeof(value)); return value;
}
static double get_rate(void) {
    AudioObjectPropertyAddress a=address(kAudioDevicePropertyNominalSampleRate); double rate=0; UInt32 size=0;
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(rate),&size,&rate)==0);
    assert(size==sizeof(rate)); return rate;
}
static void check_clock(void) {
    UInt32 period=get_u32(Device,kAudioDevicePropertyZeroTimeStampPeriod);
    assert(period>=10923);
    double rate=get_rate(), sample, next_sample;
    UInt64 ticks, seed, next_ticks, next_seed;
    mach_timebase_info_data_t base;
    assert(mach_timebase_info(&base)==KERN_SUCCESS);
    long double frequency=1000000000.0L*base.denom/base.numer;
    assert((*driver)->GetZeroTimeStamp(driver,Device,1,&sample,&ticks,&seed)==0);
    assert(seed!=0 && sample>=0 && fmod(sample,period)==0);
    double first_sample=sample;
    for(int i=0;i<2;i++) {
        usleep((useconds_t)ceil(period*500000.0/rate)+1000);
        assert((*driver)->GetZeroTimeStamp(driver,Device,1,&next_sample,&next_ticks,&next_seed)==0);
        assert(next_seed==seed && next_sample>=sample && next_ticks>=ticks);
        assert(fmod(next_sample,period)==0);
        long double mapped_ticks=(next_sample-sample)*frequency/rate;
        assert(fabsl((long double)(next_ticks-ticks)-mapped_ticks)<1);
        sample=next_sample; ticks=next_ticks;
    }
    assert(sample>=first_sample+period);
    printf("Clock contract: period=%u rate=%.0f advance=%.0f stable seed and host mapping passed\n",
           period,rate,sample-first_sample);
}
static OSStatus set_clock(CFTypeRef value, UInt32 size) {
    AudioObjectPropertyAddress a=address('cbck');
    return (*driver)->SetPropertyData(driver,Device,0,&a,0,NULL,size,&value);
}
static OSStatus steer(UInt32 version, SInt32 ppb, CFIndex length) {
    UInt32 words[3]={version,(UInt32)ppb,0};
    CFDataRef data=CFDataCreate(NULL,(const UInt8 *)words,length); assert(data);
    OSStatus status=set_clock(data,sizeof(data)); CFRelease(data); return status;
}
static SInt32 clock_offset(void) {
    AudioObjectPropertyAddress a=address('cbck'); CFDataRef data=NULL; UInt32 size=0, words[2];
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(data),&size,&data)==0 && size==sizeof(data));
    assert(CFGetTypeID(data)==CFDataGetTypeID() && CFDataGetLength(data)==sizeof(words));
    memcpy(words,CFDataGetBytePtr(data),sizeof(words)); CFRelease(data);
    assert(words[0]==1); return (SInt32)words[1];
}
// Reads the last zero timestamp until it is another one than *ticks.
static void next_period(double *sample, UInt64 *ticks, UInt64 *seed) {
    UInt64 before=*ticks;
    for(int i=0;i<5000 && *ticks==before;i++) {
        usleep(200);
        assert((*driver)->GetZeroTimeStamp(driver,Device,1,sample,ticks,seed)==0);
    }
    assert(*ticks>before);
}
static void check_steering(void) {
    AudioObjectPropertyAddress a=address('cbck'); Boolean settable=false;
    assert((*driver)->HasProperty(driver,Device,0,&a));
    assert((*driver)->IsPropertySettable(driver,Device,0,&a,&settable)==0 && settable);
    UInt32 period=get_u32(Device,kAudioDevicePropertyZeroTimeStampPeriod);
    double rate=get_rate(), sample, next_sample;
    UInt64 ticks, seed, next_ticks, next_seed;
    mach_timebase_info_data_t base;
    assert(mach_timebase_info(&base)==KERN_SUCCESS);
    long double frequency=1000000000.0L*base.denom/base.numer;
    assert(clock_offset()==0);
    SInt32 offsets[]={2000000,-2000000,1234567,0};
    for(unsigned i=0;i<sizeof(offsets)/sizeof(offsets[0]);i++) {
        assert((*driver)->GetZeroTimeStamp(driver,Device,1,&sample,&ticks,&seed)==0);
        assert(steer(1,offsets[i],8)==0 && clock_offset()==offsets[i]);
        // The next boundary still has the old speed. The one after it has the new speed.
        next_period(&sample,&ticks,&seed);
        next_period(&sample,&ticks,&seed);
        next_sample=sample; next_ticks=ticks; next_seed=seed;
        next_period(&next_sample,&next_ticks,&next_seed);
        assert(next_seed==seed && fmod(next_sample,period)==0);
        long double mapped=(next_sample-sample)*frequency/(rate*(1.0L+offsets[i]*1e-9L));
        assert(fabsl((long double)(next_ticks-ticks)-mapped)<1.001L);
    }
    assert(steer(1,777,8)==0);
    assert(steer(1,2000001,8)!=0 && steer(1,-2000001,8)!=0 && steer(1,INT32_MIN,8)!=0);
    assert(steer(2,5,8)!=0 && steer(1,5,4)!=0 && steer(1,5,12)!=0);
    assert(set_clock(NULL,sizeof(CFTypeRef))!=0 && set_clock(CFSTR("1"),sizeof(CFTypeRef))!=0);
    assert(steer(1,777,8)==0 && set_clock(NULL,0)!=0 && clock_offset()==777);
    printf("Steered clock: rate=%.0f, four speeds with one seed, invalid requests rejected\n",rate);
}
static void transfer(UInt32 operation, double time, UInt32 frames, float *audio) {
    AudioServerPlugInIOCycleInfo cycle={0};
    cycle.mInputTime.mSampleTime=time; cycle.mInputTime.mFlags=kAudioTimeStampSampleTimeValid;
    cycle.mOutputTime=cycle.mInputTime;
    assert((*driver)->DoIOOperation(driver,Device,operation==kAudioServerPlugInIOOperationReadInput?Input:Output,
           operation==kAudioServerPlugInIOOperationReadInput?2:1,operation,frames,&cycle,audio,NULL)==0);
}
struct ConcurrentChange { UInt64 action; _Atomic int ready, go; OSStatus results[2]; };
struct ChangeCall { struct ConcurrentChange *change; int index; };
static void *perform_concurrently(void *opaque) {
    struct ChangeCall *call=opaque;
    atomic_fetch_add(&call->change->ready,1);
    while (!atomic_load(&call->change->go)) { }
    call->change->results[call->index]=(*driver)->PerformDeviceConfigurationChange(driver,Device,call->change->action,NULL);
    return NULL;
}
static void change_stopped_rate(double rate) {
    AudioObjectPropertyAddress a=address(kAudioDevicePropertyNominalSampleRate);
    double before=get_rate();
    assert((*driver)->SetPropertyData(driver,Device,0,&a,0,NULL,sizeof(rate),&rate)==0);
    UInt64 action=wait_action();
    assert(get_rate()==before); // Requested is not yet committed.
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,action,NULL)==0);
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,action,NULL)!=0); // Done once.
    assert(get_rate()==rate && get_u32(Device,kAudioDevicePropertyDeviceIsRunning)==0);
}
// According to its log, macOS 27.3 does not announce a client that joins a running one. The last
// stop can then name a client that never started.
static void check_joined_clients(void) {
    assert((*driver)->StartIO(driver,Device,1)==0);
    assert((*driver)->StopIO(driver,Device,2)==0);
    assert(get_u32(Device,kAudioDevicePropertyDeviceIsRunning)==0);
    change_stopped_rate(96000);
    // The host stops all clients before it performs a change, so a start without a stop must not
    // block this change or any later one.
    assert((*driver)->StartIO(driver,Device,1)==0);
    assert((*driver)->StartIO(driver,Device,2)==0);
    assert((*driver)->StopIO(driver,Device,2)==0);
    change_stopped_rate(48000);
    puts("Joined clients: the rate changes after a stop by another client than the first");
}
static void rate_change(double rate) {
    AudioObjectPropertyAddress a;
    assert((*driver)->StopIO(driver,Device,1)==0);
    assert(get_u32(Device,kAudioDevicePropertyDeviceIsRunning)==1);
    assert((*driver)->StopIO(driver,Device,2)==0);
    change_stopped_rate(rate);
    assert((*driver)->StartIO(driver,Device,1)==0);
    assert((*driver)->StartIO(driver,Device,2)==0);
    for (AudioObjectID stream=Input;stream<=Output;stream++) {
        AudioStreamBasicDescription f={0}; UInt32 bytes=0;
        a=address(kAudioStreamPropertyVirtualFormat);
        assert((*driver)->GetPropertyData(driver,stream,0,&a,0,NULL,sizeof(f),&bytes,&f)==0);
        assert(f.mSampleRate==rate && f.mChannelsPerFrame==2 && f.mBitsPerChannel==32);
        assert(f.mFormatFlags==(kAudioFormatFlagIsFloat|kAudioFormatFlagIsPacked));
    }
}
int main(int argc, char **argv) {
    assert(argc==2 || (argc==3 && strcmp(argv[2],"--bundle")==0));
    void *library=NULL; CFPlugInRef plugin=NULL;
    if(argc==3) {
        CFURLRef url=CFURLCreateFromFileSystemRepresentation(NULL,(const UInt8 *)argv[1],strlen(argv[1]),true);
        assert(url); plugin=CFPlugInCreate(NULL,url); CFRelease(url); assert(plugin);
        CFArrayRef factories=CFPlugInFindFactoriesForPlugInTypeInPlugIn(kAudioServerPlugInTypeUUID,plugin);
        assert(factories && CFArrayGetCount(factories)==1);
        driver=CFPlugInInstanceCreate(NULL,(CFUUIDRef)CFArrayGetValueAtIndex(factories,0),kAudioServerPlugInTypeUUID);
        CFRelease(factories);
    } else {
        library=dlopen(argv[1],RTLD_NOW|RTLD_LOCAL);
        if(!library) { fprintf(stderr,"dlopen: %s\n",dlerror()); return 1; }
        void *(*factory)(CFAllocatorRef,CFUUIDRef)=dlsym(library,"ChannelBridge_Create");
        assert(factory);
        assert(factory(NULL,NULL)==NULL);
        assert(factory(NULL,kAudioServerPlugInDriverInterfaceUUID)==NULL);
        driver=factory(NULL,kAudioServerPlugInTypeUUID);
    }
    assert(driver);
    void *queried=NULL;
    assert((*driver)->QueryInterface(driver,CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID),&queried)==0 && queried==driver);
    assert((*driver)->Release(driver)==1);
    AudioServerPlugInHostInterface host={changed,copy_storage,write_storage,delete_storage,request_change};
    assert((*driver)->Initialize(driver,&host)==0);
    assert((*driver)->AbortDeviceConfigurationChange(driver,Device,0,NULL)!=0);
    AudioObjectPropertyAddress rate_address=address(kAudioDevicePropertyNominalSampleRate);
    double requested_rate=44100;
    atomic_store(&block_failed_request,1);
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    UInt64 first=wait_action();
    assert((*driver)->AbortDeviceConfigurationChange(driver,Device,first,NULL)==0);
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    atomic_store(&block_failed_request,0);
    UInt64 second=wait_action();
    assert(second!=0 && second!=first);
    assert((*driver)->AbortDeviceConfigurationChange(driver,Device,first,NULL)!=0);
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,second,NULL)==0);
    assert(get_rate()==requested_rate);
    requested_rate=48000;
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    second=wait_action();
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,second,NULL)==0);
    requested_rate=44100;
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    struct ConcurrentChange concurrent={.action=wait_action()};
    struct ChangeCall calls[2]={{&concurrent,0},{&concurrent,1}};
    pthread_t threads[2];
    for (int i=0;i<2;i++) assert(pthread_create(&threads[i],NULL,perform_concurrently,&calls[i])==0);
    while (atomic_load(&concurrent.ready)!=2) { }
    atomic_store(&concurrent.go,1);
    for (int i=0;i<2;i++) assert(pthread_join(threads[i],NULL)==0);
    assert((concurrent.results[0]==0) != (concurrent.results[1]==0));
    assert(get_rate()==requested_rate);
    requested_rate=48000;
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,wait_action(),NULL)==0);

    assert(get_u32(Plugin,kAudioObjectPropertyClass)==kAudioPlugInClassID);
    AudioObjectPropertyAddress a=address(kAudioPlugInPropertyDeviceList); UInt32 bytes=0;
    assert((*driver)->GetPropertyDataSize(driver,Plugin,0,&a,0,NULL,&bytes)==0 && bytes==4);
    assert(get_u32(Plugin,kAudioPlugInPropertyDeviceList)==Device);
    assert(get_u32(Input,kAudioStreamPropertyDirection)==1);
    assert(get_u32(Output,kAudioStreamPropertyDirection)==0);
    a=address(kAudioObjectPropertyOwnedObjects);
    AudioClassID classes[]={kAudioStreamClassID, kAudioDeviceClassID};
    AudioObjectID owned[2]={0};
    assert((*driver)->GetPropertyDataSize(driver,Device,0,&a,sizeof(classes[0]),classes,&bytes)==0 && bytes==sizeof(owned));
    assert((*driver)->GetPropertyData(driver,Device,0,&a,sizeof(classes[0]),classes,sizeof(owned),&bytes,owned)==0 && owned[0]==Input && owned[1]==Output);
    assert((*driver)->GetPropertyDataSize(driver,Plugin,0,&a,sizeof(classes[0]),classes,&bytes)==0 && bytes==0);
    assert((*driver)->GetPropertyDataSize(driver,Plugin,0,&a,sizeof(classes),classes,&bytes)==0 && bytes==4);
    assert((*driver)->GetPropertyDataSize(driver,Device,0,&a,1,classes,&bytes)!=0);
    a=address(kAudioStreamPropertyDirection); a.mScope=kAudioObjectPropertyScopeInput;
    assert(!(*driver)->HasProperty(driver,Input,0,&a));

    assert(get_u32(Device,kAudioDevicePropertyZeroTimeStampPeriod)>=10923);
    a=address(kAudioObjectPropertyCustomPropertyInfoList);
    AudioServerPlugInCustomPropertyInfo custom[3]={{0}};
    assert((*driver)->GetPropertyDataSize(driver,Device,0,&a,0,NULL,&bytes)==0 && bytes==sizeof(custom));
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(custom),&bytes,&custom)==0);
    assert(custom[0].mSelector=='cbst' && custom[0].mPropertyDataType==kAudioServerPlugInCustomPropertyDataTypeCFPropertyList && custom[0].mQualifierDataType==0);
    assert(custom[1].mSelector=='cbid' && custom[1].mPropertyDataType==kAudioServerPlugInCustomPropertyDataTypeCFString && custom[1].mQualifierDataType==0);
    assert(custom[2].mSelector=='cbck' && custom[2].mPropertyDataType==kAudioServerPlugInCustomPropertyDataTypeCFPropertyList && custom[2].mQualifierDataType==0);
    assert(steer(1,5,8)!=0 && clock_offset()==0); // A stopped clock has no speed.
    a=address('cbid'); CFStringRef identity=NULL;
    assert((*driver)->GetPropertyDataSize(driver,Device,0,&a,0,NULL,&bytes)==0 && bytes==sizeof(identity));
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(identity),&bytes,&identity)==0);
    assert(CFEqual(identity,CFSTR("0.7.0"))); CFRelease(identity);
    a=address(custom[0].mSelector); UInt64 diagnostics[6]={0}; CFDataRef data=NULL;
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(data),&bytes,&data)==0 && bytes==sizeof(data));
    assert(CFGetTypeID(data)==CFDataGetTypeID() && CFDataGetLength(data)==48);
    memcpy(diagnostics,CFDataGetBytePtr(data),48); CFRelease(data);
    UInt32 protocol=0; memcpy(&protocol,diagnostics,sizeof(protocol)); assert(protocol==1);
    CFStringRef uid=EXPECTED_UID; UInt32 id=0;
    a=address(kAudioPlugInPropertyTranslateUIDToDevice);
    assert((*driver)->GetPropertyData(driver,Plugin,0,&a,sizeof(uid),&uid,sizeof(id),&bytes,&id)==0 && id==Device);
    assert((*driver)->GetPropertyData(driver,Plugin,0,&a,0,NULL,sizeof(id),&bytes,&id)!=0);
    assert((*driver)->GetPropertyData(driver,Plugin,0,&a,sizeof(uid),&uid,1,&bytes,&id)!=0);
    a=address(kAudioObjectPropertyName); CFStringRef name=NULL;
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(name),&bytes,&name)==0);
    assert(CFEqual(name,EXPECTED_NAME)); CFRelease(name);

    AudioServerPlugInClientInfo client={1,1234,true,NULL};
    assert((*driver)->AddDeviceClient(driver,Device,&client)==0);
    client.mClientID=2; assert((*driver)->AddDeviceClient(driver,Device,&client)==0);
    check_joined_clients();
    UInt64 seed, ticks; double sample;
    assert((*driver)->StartIO(driver,Device,1)==0);
    assert((*driver)->GetZeroTimeStamp(driver,Device,1,&sample,&ticks,&seed)==0);
    UInt64 original_seed=seed;
    assert((*driver)->StartIO(driver,Device,2)==0);
    assert((*driver)->GetZeroTimeStamp(driver,Device,1,&sample,&ticks,&seed)==0 && seed==original_seed);

    float sent[512], received[512];
    for(int i=0;i<512;i++) sent[i]=(i%2)?-.5f:.25f;
    transfer(kAudioServerPlugInIOOperationWriteMix,128.25,255,sent);
    transfer(kAudioServerPlugInIOOperationReadInput,128.5,256,received);
    for(int i=0;i<510;i++) assert(received[i]==sent[i]);
    assert(received[510]==0 && received[511]==0);
    a=address('cbst');
    data=NULL;
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(data),&bytes,&data)==0 && bytes==sizeof(data));
    assert(CFGetTypeID(data)==CFDataGetTypeID() && CFDataGetLength(data)==48);
    memcpy(diagnostics,CFDataGetBytePtr(data),48); CFRelease(data);
    UInt32 reserved=1; memcpy(&reserved,(char *)diagnostics+4,sizeof(reserved));
    assert(reserved==0);
    assert(diagnostics[1]==original_seed && diagnostics[2]==255 && diagnostics[3]==1);
    assert(diagnostics[4]==0 && diagnostics[5]==0);
    transfer(kAudioServerPlugInIOOperationReadInput,400,256,received);
    transfer(kAudioServerPlugInIOOperationReadInput,128,256,received);
    assert(received[0]==.25f && received[1]==-.5f); // No global ring clearing.
    for(UInt64 frame=1024;frame<1024+65536*3;frame+=256) {
        transfer(kAudioServerPlugInIOOperationWriteMix,frame,256,sent);
        transfer(kAudioServerPlugInIOOperationReadInput,frame,256,received);
        for(int i=0;i<512;i++) assert(received[i]==sent[i]);
    }

    float large_sent[10000], large_received[10000];
    for(int i=0;i<10000;i++) large_sent[i]=(float)(i+1)/16384.0f;
    transfer(kAudioServerPlugInIOOperationWriteMix,4503599627370495.5,5000,large_sent);
    transfer(kAudioServerPlugInIOOperationReadInput,4503599627370495.0,4096,large_received);
    transfer(kAudioServerPlugInIOOperationReadInput,4503599627374591.0,904,large_received+8192);
    for(int i=0;i<10000;i++) assert(large_received[i]==large_sent[i]);
    float nonfinite[]={NAN,-0.5f,0.25f,INFINITY};
    float clean[4];
    transfer(kAudioServerPlugInIOOperationWriteMix,60000,2,nonfinite);
    transfer(kAudioServerPlugInIOOperationReadInput,60000,2,clean);
    assert(isnan(nonfinite[0]) && isinf(nonfinite[3]));
    assert(clean[0]==0 && clean[1]==-0.5f && clean[2]==0.25f && clean[3]==0);
    a=address('cbst'); data=NULL;
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(data),&bytes,&data)==0);
    memcpy(diagnostics,CFDataGetBytePtr(data),48); CFRelease(data);
    UInt64 missing_before_invalid=diagnostics[3];
    AudioServerPlugInIOCycleInfo invalid_cycle={0};
    assert((*driver)->DoIOOperation(driver,Device,Input,2,kAudioServerPlugInIOOperationReadInput,256,&invalid_cycle,received,NULL)!=0);
    for(int i=0;i<512;i++) assert(received[i]==0);
    assert((*driver)->DoIOOperation(driver,Device,Output,1,kAudioServerPlugInIOOperationWriteMix,256,&invalid_cycle,sent,NULL)!=0);
    a=address('cbst'); data=NULL;
    assert((*driver)->GetPropertyData(driver,Device,0,&a,0,NULL,sizeof(data),&bytes,&data)==0);
    memcpy(diagnostics,CFDataGetBytePtr(data),48); CFRelease(data);
    assert(diagnostics[3]==missing_before_invalid+256 && diagnostics[4]==256 && diagnostics[5]==2);

    double rates[]={44100,48000,96000,32000,192000,768000,48000};
    for(unsigned i=0;i<sizeof(rates)/sizeof(rates[0]);i++) {
        rate_change(rates[i]);
        if(i==0) check_clock();
        if(rates[i]==768000) check_steering();
        else assert(clock_offset()==0); // A restart gives up the speed.
    }
    assert((*driver)->GetZeroTimeStamp(driver,Device,1,&sample,&ticks,&seed)==0 && seed!=original_seed);
    transfer(kAudioServerPlugInIOOperationReadInput,128,256,received);
    for(int i=0;i<512;i++) assert(received[i]==0); // Old timeline cannot leak.

    assert((*driver)->StopIO(driver,Device,1)==0);
    assert(get_u32(Device,kAudioDevicePropertyDeviceIsRunning)==1);
    assert((*driver)->StopIO(driver,Device,2)==0);
    assert(get_u32(Device,kAudioDevicePropertyDeviceIsRunning)==0);
    assert((*driver)->StopIO(driver,Device,2)!=0);
    client.mClientID=1; assert((*driver)->RemoveDeviceClient(driver,Device,&client)==0);
    client.mClientID=2; assert((*driver)->RemoveDeviceClient(driver,Device,&client)==0);
    requested_rate=44100;
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    UInt64 abandoned=wait_action();
    assert((*driver)->Release(driver)==0);
    assert((*driver)->AddRef(driver)==1);
    assert((*driver)->Initialize(driver,&host)==0);
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,abandoned,NULL)!=0);
    assert((*driver)->SetPropertyData(driver,Device,0,&rate_address,0,NULL,sizeof(requested_rate),&requested_rate)==0);
    assert((*driver)->PerformDeviceConfigurationChange(driver,Device,wait_action(),NULL)==0);
    assert((*driver)->Release(driver)==0);
    if(library) assert(dlclose(library)==0);
    if(plugin) CFRelease(plugin);
    puts("Rust driver: real C factory/interface, properties, clients, partial audio, wrap, seven async rates and epochs passed (fake HAL)");
    return 0;
}
